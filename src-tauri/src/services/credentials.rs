use std::collections::{BTreeMap, HashMap};

use crate::providers::{
    keys::{KeyAddress, KeyProvider},
    retired, ProviderId,
};
use crate::storage::{EchoStorage, KeyRecord, KeyStatus, PersistedSettings, SettingsUpdate};
use polish::{fingerprint, refused, service_of, KeyChange, KeyRef, ResolvedKey};

pub(crate) mod polish;

const MAX_API_KEY_BYTES: usize = 4 * 1024;

fn service_name() -> &'static str {
    static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(|| {
        let config: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json"))
            .expect("embedded Tauri configuration should be valid");
        config["identifier"]
            .as_str()
            .expect("Tauri identifier should be configured")
            .to_owned()
    })
}

/// Result of an explicit saved-key search. It never carries key material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindOutcome {
    Found,
    NotFound,
    Invalid,
    Unavailable,
    AlreadySaved,
    SaveFailed,
}

/// Why a recording with a local fallback has no key to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoKey {
    Missing,
    /// The provider refused the saved key, or its contents cannot be a key.
    Invalid,
    /// The store or the settings could not be read, which says nothing about the key.
    Unavailable,
}

/// Result of an explicit key deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteOutcome {
    Deleted,
    NotFound,
    /// The credential store did not say whether the key is gone, or Echo could not record it.
    Unconfirmed,
}

/// Runs one deletion through `delete`, the store's own step. macOS answers a deletion without
/// saying whether it happened, so exactly one more attempt asks it. Only a missing item confirms
/// the first deletion, and no attempt reads the key.
fn delete_confirmed(
    mut delete: impl FnMut() -> Result<DeleteOutcome, String>,
) -> Result<DeleteOutcome, String> {
    let first = delete()?;
    if first != DeleteOutcome::Unconfirmed {
        return Ok(first);
    }
    Ok(match delete() {
        Ok(DeleteOutcome::NotFound) => DeleteOutcome::Deleted,
        _ => DeleteOutcome::Unconfirmed,
    })
}

pub(crate) trait AccountStore {
    fn read_item(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn write_item(&self, service: &str, account: &str, key: &str) -> Result<(), String>;
    fn delete_item(&self, service: &str, account: &str) -> Result<DeleteOutcome, String>;
}

pub(crate) trait CredentialStore: AccountStore {
    #[cfg(test)]
    fn write(&self, service: &str, provider: ProviderId, key: &str) -> Result<(), String> {
        self.write_item(service, provider.account(), key)
    }
    #[cfg(test)]
    fn delete(&self, service: &str, provider: ProviderId) -> Result<(), String> {
        self.delete_item(service, provider.account()).map(|_| ())
    }
}

impl<T: AccountStore> CredentialStore for T {}

struct NativeCredentialStore;

impl AccountStore for NativeCredentialStore {
    fn read_item(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let entry = keychain_entry(service, account)?;
        match entry.get_password() {
            Ok(key) => Ok(Some(key)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err("Keychain read failed.".into()),
        }
    }

    fn write_item(&self, service: &str, account: &str, key: &str) -> Result<(), String> {
        keychain_entry(service, account)?
            .set_password(key)
            .map_err(|_| "Keychain write failed.".to_string())
    }
    fn delete_item(&self, service: &str, account: &str) -> Result<DeleteOutcome, String> {
        match keychain_entry(service, account)?.delete_credential() {
            // keyring 3.6.3 drops the status macOS returns for the deletion, so its success
            // confirms only that the item was there. `delete_confirmed` then asks once more.
            Ok(()) if cfg!(target_os = "macos") => Ok(DeleteOutcome::Unconfirmed),
            Ok(()) => Ok(DeleteOutcome::Deleted),
            Err(keyring::Error::NoEntry) => Ok(DeleteOutcome::NotFound),
            Err(_) => Err("Keychain delete failed.".into()),
        }
    }
}

/// The backend stays dormant until an explicit save, removal, saved-key search or saved-key use.
pub struct CredentialService {
    pub(crate) polish: std::sync::Arc<polish::Authority>,
    store: std::sync::Arc<dyn CredentialStore + Send + Sync>,
    operations: BTreeMap<&'static str, std::sync::Mutex<()>>,
}

/// The item a provider's key is in, held until the operation on it ends.
struct Locked<'a> {
    address: KeyAddress,
    /// The refusals of its key just before `settings` were read.
    refusals: Option<u64>,
    settings: PersistedSettings,
    _operation: std::sync::MutexGuard<'a, ()>,
}

impl Default for CredentialService {
    fn default() -> Self {
        Self::new(NativeCredentialStore)
    }
}

impl CredentialService {
    pub(crate) fn new(store: impl CredentialStore + Send + Sync + 'static) -> Self {
        Self {
            polish: Default::default(),
            store: std::sync::Arc::new(store),
            operations: KeyAddress::ALL
                .into_iter()
                .map(KeyAddress::account)
                .chain(retired::ACCOUNTS)
                .map(|account| (account, std::sync::Mutex::new(())))
                .collect(),
        }
    }

    pub fn presence(&self, settings: &PersistedSettings) -> HashMap<String, bool> {
        list_presence(settings)
    }

    fn lock_item(&self, address: KeyAddress) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        self.operations[address.account()]
            .lock()
            .map_err(|_| "Credential operation unavailable. Try again.".to_string())
    }

    /// Locks the item this company's key is in. If another item was selected while waiting,
    /// starts over with that one.
    fn lock_selected(
        &self,
        storage: &EchoStorage,
        provider: KeyProvider,
        unreadable: impl Fn() -> String,
    ) -> Result<Locked<'_>, String> {
        let read = || {
            let settings = storage.read_settings().map_err(|_| unreadable())?.settings;
            Ok::<_, String>((provider.address(settings.groq_slot), settings))
        };
        let mut address = read()?.0;
        loop {
            let operation = self.lock_item(address)?;
            let refusals = self.polish.refusals(address);
            let (selected, settings) = read()?;
            if selected == address {
                return Ok(Locked {
                    address,
                    refusals,
                    settings,
                    _operation: operation,
                });
            }
            address = selected;
        }
    }

    /// Deletes the key of a retired account, the only key a caller can name. The current keys are
    /// changed through the editor in `polish`, which inspects them first.
    ///
    /// Refuses while Hosted still selects the account, because no replacement has committed. Once
    /// left, a retired model cannot be selected again, so a later save cannot undo this check.
    /// Only a confirmed deletion or a missing key clears the marker, because the marker is what
    /// keeps "Delete key" on screen.
    pub fn remove_retired(
        &self,
        storage: &EchoStorage,
        id: &str,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<DeleteOutcome, String> {
        let account = retired::account(id).ok_or_else(removal_error)?;
        let _operation = self.operations[account]
            .lock()
            .map_err(|_| "Credential operation unavailable. Try again.".to_string())?;
        let settings = storage
            .read_settings()
            .map_err(|_| removal_error())?
            .settings;
        if settings.needs_hosted_model() && settings.provider_id == account {
            return Err(removal_error());
        }
        if settings.provider_key_saved.get(account) != Some(&true) {
            return Ok(DeleteOutcome::NotFound);
        }
        let outcome = delete_confirmed(|| self.store.delete_item(service_name(), account))
            .map_err(|_| removal_error())?;
        if outcome == DeleteOutcome::Unconfirmed {
            return Ok(outcome);
        }
        Ok(match storage.set_provider_key_saved(account, false) {
            Ok(update) => {
                if let Some(update) = update {
                    publish(&update);
                }
                outcome
            }
            Err(_) => DeleteOutcome::Unconfirmed,
        })
    }

    /// The saved key of `provider` as Echo knows it now, or nothing when none is saved. It reads
    /// only Echo's own settings and never the store. The settings are read first, so a key that is
    /// adopted in between counts as not saved.
    pub(crate) fn saved_key(&self, storage: &EchoStorage, provider: ProviderId) -> Option<KeyRef> {
        let settings = storage.read_settings().ok()?.settings;
        let address = provider.key_provider().address(settings.groq_slot);
        settings
            .key_saved(provider)
            .then(|| self.polish.current(address))
    }

    /// Reads the selected key for one job. Its reference ties every later result to this key.
    pub fn resolve(
        &self,
        storage: &EchoStorage,
        provider: ProviderId,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<ResolvedKey, String> {
        self.resolve_key(storage, provider.key_provider(), publish)
    }

    /// Reads the key of a recording with a local fallback. A key the provider refused is not
    /// read again. One refused during the read is not handed out.
    pub(crate) fn resolve_unrefused(
        &self,
        storage: &EchoStorage,
        provider: ProviderId,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<ResolvedKey, NoKey> {
        let provider = provider.key_provider();
        let mut change = None;
        let item = self
            .lock_selected(storage, provider, metadata_error)
            .map_err(|_| NoKey::Unavailable)?;
        if !item.settings.key_saved_for(provider) {
            return Err(NoKey::Missing);
        }
        if item.refusals.is_none() || refused(&item.settings, provider) {
            return Err(NoKey::Invalid);
        }
        let (key, rotated) = self
            .read_locked(storage, item.address, &mut change, publish)
            .map_err(|_| NoKey::Unavailable)?
            .ok_or(NoKey::Missing)?;
        // A key that another program put there is not the refused one.
        if !rotated && self.polish.refusals(item.address) != item.refusals {
            return Err(NoKey::Invalid);
        }
        key.checked().map_err(|_| NoKey::Invalid)
    }

    fn resolve_key(
        &self,
        storage: &EchoStorage,
        provider: KeyProvider,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<ResolvedKey, String> {
        let mut change = None;
        let item = self.lock_selected(storage, provider, metadata_error)?;
        if !item.settings.key_saved_for(provider) {
            return Err(missing_key());
        }
        let (key, _) = self
            .read_locked(storage, item.address, &mut change, publish)?
            .ok_or_else(missing_key)?;
        key.checked()
    }

    /// Reads the item at `address`, whose lock the caller holds, and saves what that shows. The
    /// contents are not checked yet. The second value is true when another program had replaced
    /// the key. The caller drops `change` after the lock.
    fn read_locked<'a>(
        &'a self,
        storage: &EchoStorage,
        address: KeyAddress,
        change: &mut Option<KeyChange<'a>>,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<Option<(ResolvedKey, bool)>, String> {
        let found = match self.store.read_item(service_of(address), address.account()) {
            Ok(Some(key)) => key,
            other => {
                *change = Some(self.polish.change(address));
                other.map_err(|_| "Keychain read failed.".to_string())?;
                self.record(storage, address, KeyRecord::item(false), None, publish)?;
                return Ok(None);
            }
        };
        let (reference, rotated, seen) = self.polish.observe_key(address, &found);
        *change = Some(seen);
        if rotated {
            // Another program replaced the key, so the last answer was about another one.
            let unchecked = KeyRecord::checked(KeyStatus::Unchecked);
            let found = Some(fingerprint(&found));
            self.record(storage, address, unchecked, found, publish)?;
        }
        let key = ResolvedKey {
            key: found,
            reference,
            authority: self.polish.clone(),
        };
        Ok(Some((key, rotated)))
    }

    /// Adopts a valid OS item already saved under Echo's identity. It never writes or deletes it.
    pub fn find(
        &self,
        storage: &EchoStorage,
        provider: ProviderId,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<FindOutcome, String> {
        let _change;
        let item = self.lock_selected(storage, provider.key_provider(), search_error)?;
        let address = item.address;
        if item.settings.key_saved(provider) {
            return Ok(FindOutcome::AlreadySaved);
        }
        // Read failures carry OS detail; the outcome alone leaves Rust.
        let Ok(found) = self.store.read_item(service_of(address), address.account()) else {
            return Ok(FindOutcome::Unavailable);
        };
        let Some(key) = found else {
            return Ok(FindOutcome::NotFound);
        };
        if validate_api_key(&key).is_err() {
            return Ok(FindOutcome::Invalid);
        }
        let found = Some(fingerprint(&key));
        drop(key);
        _change = self.polish.change(address);
        // A valid key was read, so a failed commit is an outcome rather than a search failure.
        if self
            .record(storage, address, KeyRecord::item(true), found, publish)
            .is_err()
        {
            return Ok(FindOutcome::SaveFailed);
        }
        Ok(FindOutcome::Found)
    }

    /// Records what the provider answered for `key`. Answers false, and writes nothing, when the
    /// key has changed or was refused since.
    pub(crate) fn record_status(
        &self,
        storage: &EchoStorage,
        key: KeyRef,
        status: KeyStatus,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<bool, String> {
        let update = storage
            .record_key(key.address(), KeyRecord::checked(status), || {
                self.polish.is_current(key)
            })
            .map_err(|_| metadata_error())?;
        if let Some(update) = update {
            publish(&update);
            return Ok(true);
        }
        Ok(self.polish.is_current(key))
    }

    /// Saves a status for what `address` holds now: `found`, if Echo knows it. If the commit
    /// fails, the next read of the item still finds that the saved status is about another key.
    /// The caller holds the item's lock.
    fn record(
        &self,
        storage: &EchoStorage,
        address: KeyAddress,
        record: KeyRecord,
        found: Option<[u8; 32]>,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<(), String> {
        let key = self.polish.doubt(address);
        let update = storage
            .record_key(address, record, || true)
            .map_err(|_| metadata_error())?;
        self.polish.settle(key, found);
        if let Some(update) = update {
            publish(&update);
        }
        Ok(())
    }

    /// The OS accepted a new key that Echo could not read back. The operation has already
    /// failed, so a status that cannot be saved either waits for the next read.
    fn record_unverified(
        &self,
        storage: &EchoStorage,
        address: KeyAddress,
        publish: impl FnOnce(&SettingsUpdate),
    ) {
        let unchecked = KeyRecord::checked(KeyStatus::Unchecked);
        let _ = self.record(storage, address, unchecked, None, publish);
    }
}

/// Searches that fail before a result exists share one message that never claims a key was found.
pub(crate) fn search_error() -> String {
    "Saved key search failed. Try again.".into()
}

fn removal_error() -> String {
    "Credential removal failed. Try again.".into()
}

fn metadata_error() -> String {
    "Credential settings could not be saved. Try again.".into()
}

fn list_presence(settings: &PersistedSettings) -> HashMap<String, bool> {
    ProviderId::ALL
        .into_iter()
        .map(|provider| (provider.as_str().into(), settings.key_saved(provider)))
        .collect()
}

fn keychain_entry(service: &str, account: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(service, account).map_err(|_| "Keychain is unavailable.".to_string())
}

pub(crate) fn validate_api_key(api_key: &str) -> Result<&str, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("API key must not be empty.".to_string());
    }
    if api_key.len() > MAX_API_KEY_BYTES {
        return Err("API key is too large.".to_string());
    }
    Ok(api_key)
}

fn missing_key() -> String {
    "Add and verify an API key for the selected provider before recording.".to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage::test_support::{cleanup, initialized, test_database};
    use crate::test_support::clear_child_environment;

    /// The services released builds save speech keys and correction keys under.
    pub(crate) const ITEM_SERVICES: [&str; 2] =
        ["app.echostt.desktop", "app.echostt.desktop.polish"];

    #[derive(Clone, Default)]
    pub(crate) struct CountingStore(pub(super) std::sync::Arc<std::sync::Mutex<CountingState>>);

    #[derive(Default)]
    pub(super) struct CountingState {
        pub(super) values: BTreeMap<(String, String), String>,
        calls: Vec<&'static str>,
        read: Vec<String>,
        denied: bool,
        pub(super) after_read: Option<Box<dyn FnOnce() + Send>>,
        pub(super) before_write: Option<Box<dyn FnOnce() + Send>>,
        before_delete: Option<Box<dyn FnOnce() + Send>>,
        pub(super) fail_write: bool,
        pub(super) lose_write: bool,
        pub(super) fail_delete: bool,
        /// Scripted answers for the next deletions. Any success also takes the item away.
        pub(super) deletions: std::collections::VecDeque<Result<DeleteOutcome, String>>,
        /// Answers every deletion the way keyring does on macOS when the item stays.
        pub(super) unconfirmed_delete: bool,
    }

    impl CountingStore {
        pub(crate) fn calls(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().calls.clone()
        }
        pub(crate) fn deny_reads(&self, denied: bool) {
            self.0.lock().unwrap().denied = denied;
        }
        pub(crate) fn forget_keys(&self) {
            self.0.lock().unwrap().values.clear();
        }
        /// Another program changes what every saved item holds.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        pub(crate) fn overwrite_keys(&self, contents: &str) {
            let mut state = self.0.lock().unwrap();
            state
                .values
                .values_mut()
                .for_each(|key| *key = contents.into());
        }
        pub(crate) fn pause_after_read(&self, hook: impl FnOnce() + Send + 'static) {
            self.0.lock().unwrap().after_read = Some(Box::new(hook));
        }
        pub(crate) fn answer_deletions_unconfirmed(&self) {
            self.0.lock().unwrap().unconfirmed_delete = true;
        }
        /// The account of every read since the last reset.
        pub(crate) fn read_accounts(&self) -> Vec<String> {
            self.0.lock().unwrap().read.clone()
        }
        pub(crate) fn reset_calls(&self) {
            let mut state = self.0.lock().unwrap();
            state.calls.clear();
            state.read.clear();
        }
    }

    /// The store calls of one change through the key editor. The inspection reads the item twice,
    /// and the change reads it once more before `then`.
    fn edited(then: &[&'static str]) -> Vec<&'static str> {
        let calls = ["read", "read", "read"].iter().chain(then);
        calls.flat_map(|call| ["construct", *call]).collect()
    }

    impl AccountStore for CountingStore {
        fn read_item(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            let mut state = self.0.lock().unwrap();
            state.calls.extend(["construct", "read"]);
            state.read.push(account.into());
            if state.denied {
                return Err("private OS detail".into());
            }
            let value = state.values.get(&(service.into(), account.into())).cloned();
            let hook = state.after_read.take();
            drop(state);
            if let Some(hook) = hook {
                hook()
            }
            Ok(value)
        }
        fn write_item(&self, service: &str, account: &str, key: &str) -> Result<(), String> {
            let mut state = self.0.lock().unwrap();
            state.calls.extend(["construct", "write"]);
            if let Some(hook) = state.before_write.take() {
                drop(state);
                hook();
                state = self.0.lock().unwrap();
            }
            if state.fail_write {
                return Err("private OS detail".into());
            }
            if !state.lose_write {
                state
                    .values
                    .insert((service.into(), account.into()), key.into());
            }
            Ok(())
        }
        fn delete_item(&self, service: &str, account: &str) -> Result<DeleteOutcome, String> {
            let mut state = self.0.lock().unwrap();
            state.calls.extend(["construct", "delete"]);
            if let Some(hook) = state.before_delete.take() {
                drop(state);
                hook();
                state = self.0.lock().unwrap();
            }
            if state.fail_delete {
                return Err("private OS detail".into());
            }
            let address = (service.into(), account.into());
            if let Some(answer) = state.deletions.pop_front() {
                if answer.is_ok() {
                    state.values.remove(&address);
                }
                return answer;
            }
            if state.unconfirmed_delete && state.values.contains_key(&address) {
                return Ok(DeleteOutcome::Unconfirmed);
            }
            Ok(match state.values.remove(&address) {
                None => DeleteOutcome::NotFound,
                Some(_) => DeleteOutcome::Deleted,
            })
        }
    }

    // Keep: real SQLite commits and the injected backend prove native marker ordering for every provider.
    #[test]
    fn credentials_save_remove_and_missing_resolution_commit_before_publication() {
        for provider in ProviderId::ALL {
            let path = test_database("echo-credential");
            let storage = initialized(&path);
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            let marker =
                || storage.read_settings().unwrap().settings.provider_key_saved[provider.account()];
            let publications = std::cell::Cell::new(0);
            assert_eq!(
                service
                    .resolve(&storage, provider, |_| panic!("false marker published"))
                    .unwrap_err(),
                missing_key()
            );
            assert!(store.calls().is_empty());
            service
                .save(&storage, provider, "  synthetic-fixture  ", |update| {
                    assert!(marker());
                    assert!(update.current.settings.provider_key_saved[provider.account()]);
                    publications.set(publications.get() + 1);
                })
                .unwrap();
            assert_eq!(store.calls(), edited(&["write", "read"]));
            // A legacy environment choice cannot hide an explicitly saved OS item.
            let mut row = crate::storage::test_support::legacy_settings(
                &storage.read_settings().unwrap().settings,
            );
            row["providerCredentialModes"] = serde_json::json!({provider.account(): "env"});
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute("UPDATE settings SET value_json=?1", [row.to_string()])
                .unwrap();
            assert_eq!(
                service
                    .resolve(&storage, provider, |_| panic!("unchanged marker published"))
                    .unwrap(),
                "synthetic-fixture"
            );
            store.0.lock().unwrap().denied = true;
            assert_eq!(
                service
                    .resolve(&storage, provider, |_| panic!("denial cleared metadata"))
                    .unwrap_err(),
                "Keychain read failed."
            );
            assert!(marker());
            store.0.lock().unwrap().denied = false;
            store.delete(service_name(), provider).unwrap();
            store.reset_calls();
            assert_eq!(
                service
                    .resolve(&storage, provider, |update| {
                        assert!(!marker());
                        assert!(!update.current.settings.provider_key_saved[provider.account()]);
                        publications.set(publications.get() + 1);
                    })
                    .unwrap_err(),
                missing_key()
            );
            assert!(!marker());
            assert_eq!(store.calls(), ["construct", "read"]);
            assert_eq!(publications.get(), 2);
            store.reset_calls();
            assert!(service
                .resolve(&storage, provider, |_| panic!("missing republished"))
                .is_err());
            assert!(store.calls().is_empty());
            for missing in [false, true] {
                service
                    .save(&storage, provider, "synthetic-fixture", |_| {})
                    .unwrap();
                if missing {
                    store.delete(service_name(), provider).unwrap();
                }
                store.reset_calls();
                service
                    .remove(&storage, provider, |_| {
                        assert!(!marker());
                    })
                    .unwrap();
                assert!(!marker());
                let calls = if missing {
                    ["construct", "read"].repeat(2)
                } else {
                    edited(&["delete"])
                };
                assert_eq!(store.calls(), calls);
            }
            drop(storage);
            cleanup(&path);
        }
    }

    // Keep: "Delete key" stays on screen while the marker is true, so only an outcome that says
    // the key is gone may clear it, and a restart must not lose the retry.
    #[test]
    fn retired_keys_are_deleted_only_on_request_and_keep_their_marker_until_confirmed() {
        let other = ProviderId::GroqWhisperTurbo;
        for account in retired::ACCOUNTS {
            for (case, expected) in [
                ("deleted", Ok(DeleteOutcome::Deleted)),
                ("missing", Ok(DeleteOutcome::NotFound)),
                ("unconfirmed", Ok(DeleteOutcome::Unconfirmed)),
                ("denied", Err(removal_error())),
                ("metadata", Ok(DeleteOutcome::Unconfirmed)),
            ] {
                let path = test_database("echo-credential-retired");
                let storage = initialized(&path);
                let store = CountingStore::default();
                let service = CredentialService::new(store.clone());
                let saved = |storage: &crate::storage::EchoStorage| {
                    let settings = storage.read_settings().unwrap().settings;
                    settings.provider_key_saved.get(account) == Some(&true)
                };
                service
                    .save(&storage, other, "synthetic-other", |_| {})
                    .unwrap();
                let unmarked =
                    service.remove_retired(&storage, account, |_| panic!("nothing changed"));
                assert_eq!(unmarked, Ok(DeleteOutcome::NotFound));
                assert_eq!(store.calls().iter().filter(|c| **c == "delete").count(), 0);

                for key in retired::ACCOUNTS {
                    if case != "missing" || key != account {
                        store
                            .write_item(service_name(), key, "synthetic-retired")
                            .unwrap();
                    }
                    storage.set_provider_key_saved(key, true).unwrap();
                }
                {
                    let mut state = store.0.lock().unwrap();
                    state.fail_delete = case == "denied";
                    state.unconfirmed_delete = case == "unconfirmed";
                }
                if case == "metadata" {
                    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'private database detail'); END;").unwrap();
                }
                store.reset_calls();
                let published = std::cell::Cell::new(0);
                let outcome = service.remove_retired(&storage, account, |update| {
                    assert!(!saved(&storage));
                    assert_ne!(
                        update.current.settings.provider_key_saved.get(account),
                        Some(&true)
                    );
                    published.set(published.get() + 1);
                });
                assert_eq!(outcome, expected, "{account} {case}");
                // The key itself is never read to check that it is gone.
                let attempts = 1 + usize::from(case == "unconfirmed");
                assert_eq!(store.calls(), ["construct", "delete"].repeat(attempts));
                let cleared = matches!(case, "deleted" | "missing");
                assert_eq!(saved(&storage), !cleared);
                assert_eq!(published.get(), usize::from(cleared));

                // The next launch can still finish what this one could not confirm.
                drop(storage);
                {
                    let mut state = store.0.lock().unwrap();
                    state.fail_delete = false;
                    state.unconfirmed_delete = false;
                }
                if case == "metadata" {
                    rusqlite::Connection::open(&path)
                        .unwrap()
                        .execute_batch("DROP TRIGGER reject_metadata;")
                        .unwrap();
                }
                let storage = initialized(&path);
                let service = CredentialService::new(store.clone());
                assert_eq!(saved(&storage), !cleared);
                assert_eq!(
                    service.remove_retired(&storage, account, |_| {}),
                    Ok(if matches!(case, "denied" | "unconfirmed") {
                        DeleteOutcome::Deleted
                    } else {
                        DeleteOutcome::NotFound
                    })
                );
                assert!(!saved(&storage));
                let kept = retired::ACCOUNTS.into_iter().find(|key| *key != account);
                let mut accounts = [
                    (service_name().to_string(), kept.unwrap().to_string()),
                    (service_name().to_string(), other.account().to_string()),
                ];
                accounts.sort();
                assert!(store.0.lock().unwrap().values.keys().eq(accounts.iter()));
                let markers = storage.read_settings().unwrap().settings.provider_key_saved;
                assert!(markers[kept.unwrap()] && markers[other.account()]);
                drop(storage);
                cleanup(&path);
            }
        }
    }

    fn status(storage: &crate::storage::EchoStorage, account: &str) -> Option<String> {
        let settings = storage.read_settings().unwrap().settings;
        settings.provider_key_statuses.get(account).cloned()
    }

    fn set_status(storage: &crate::storage::EchoStorage, account: &str, status: &str) {
        let revision = storage.read_settings().unwrap().revision;
        let patch = crate::storage::test_support::status_patch(account, status);
        storage.update_settings(revision, patch).unwrap();
    }

    // Keep: macOS reports a deletion as done without saying whether it was. One more attempt is
    // the only evidence Echo asks for, and it never reads the key to find out.
    #[test]
    fn a_deletion_is_confirmed_by_exactly_one_more_attempt() {
        use DeleteOutcome::*;
        let failed = || Err("private OS detail".to_string());
        for id in ProviderId::ALL
            .map(ProviderId::as_str)
            .into_iter()
            .chain(retired::ACCOUNTS)
        {
            let account = ProviderId::try_from(id).map_or(id, ProviderId::account);
            for (script, expected) in [
                (vec![Ok(NotFound)], Ok(NotFound)),
                (vec![failed()], Err(removal_error())),
                (vec![Ok(Deleted)], Ok(Deleted)),
                (vec![Ok(Unconfirmed), Ok(NotFound)], Ok(Deleted)),
                (vec![Ok(Unconfirmed), Ok(Unconfirmed)], Ok(Unconfirmed)),
                (vec![Ok(Unconfirmed), Ok(Deleted)], Ok(Unconfirmed)),
                (vec![Ok(Unconfirmed), failed()], Ok(Unconfirmed)),
            ] {
                let path = test_database("echo-credential-second-delete");
                let storage = initialized(&path);
                let store = CountingStore::default();
                let service = CredentialService::new(store.clone());
                storage.set_provider_key_saved(account, true).unwrap();
                let current = id != account || ProviderId::try_from(id).is_ok();
                if current {
                    set_status(&storage, account, "valid");
                }
                let before = storage.read_settings().unwrap();
                store
                    .write_item(service_name(), account, "synthetic-fixture")
                    .unwrap();
                store.reset_calls();
                store.0.lock().unwrap().deletions = script.clone().into();
                let published = std::cell::Cell::new(0);
                let publish = |_: &SettingsUpdate| published.set(published.get() + 1);
                if let Ok(provider) = ProviderId::try_from(id) {
                    // The inspection found the key, so a missing one was removed all the same.
                    let expected = match &expected {
                        Ok(NotFound) => Ok(Deleted),
                        Err(_) => Err("io_failed"),
                        Ok(outcome) => Ok(*outcome),
                    };
                    let outcome = service.remove(&storage, provider, publish);
                    assert_eq!(outcome, expected, "{id} {script:?}");
                    assert_eq!(store.calls(), edited(&vec!["delete"; script.len()]));
                } else {
                    let outcome = service.remove_retired(&storage, id, publish);
                    assert_eq!(outcome, expected, "{id} {script:?}");
                    assert_eq!(store.calls(), ["construct", "delete"].repeat(script.len()));
                }
                let cleared = matches!(expected, Ok(Deleted | NotFound));
                assert_eq!(published.get(), usize::from(cleared));
                if !cleared {
                    assert_eq!(storage.read_settings().unwrap(), before);
                }
                let saved = storage.read_settings().unwrap().settings.provider_key_saved;
                assert_eq!(saved.get(account) != Some(&true), cleared, "{id}");
                if current && cleared {
                    assert_eq!(status(&storage, account).as_deref(), Some("unchecked"));
                }
                drop(storage);
                cleanup(&path);
            }
        }
    }

    // Keep: a status describes the key that was checked, so any change of the saved key resets
    // it in the same commit. The renderer cannot reset it when a newer draft is waiting.
    #[test]
    fn replacing_adopting_removing_or_losing_a_key_resets_its_status_in_the_same_commit() {
        for provider in ProviderId::ALL {
            for change in ["replace", "adopt", "remove", "lose"] {
                let path = test_database("echo-credential-status");
                let storage = initialized(&path);
                let store = CountingStore::default();
                let service = CredentialService::new(store.clone());
                let account = provider.account();
                if change != "adopt" {
                    service
                        .save(&storage, provider, "synthetic-1", |_| {})
                        .unwrap();
                }
                if change == "lose" {
                    store.delete(service_name(), provider).unwrap();
                }
                store
                    .write_item(service_name(), "synthetic-other", "x")
                    .unwrap();
                if change == "adopt" {
                    store
                        .write(service_name(), provider, "synthetic-1")
                        .unwrap();
                }
                set_status(
                    &storage,
                    account,
                    if change == "adopt" {
                        "invalid"
                    } else {
                        "valid"
                    },
                );
                let before = storage.read_settings().unwrap().revision;
                let commits = std::cell::RefCell::new(Vec::new());
                let publish = |update: &crate::storage::SettingsUpdate| {
                    let settings = &update.current.settings;
                    commits.borrow_mut().push((
                        update.current.revision,
                        settings.key_saved(provider),
                        settings.provider_key_statuses.get(account).cloned(),
                    ));
                };
                match change {
                    "replace" => service
                        .save(&storage, provider, "synthetic-2", publish)
                        .unwrap(),
                    "adopt" => {
                        let found = service.find(&storage, provider, publish);
                        assert_eq!(found, Ok(FindOutcome::Found));
                    }
                    "remove" => {
                        service.remove(&storage, provider, publish).unwrap();
                    }
                    _ => assert!(service.resolve(&storage, provider, publish).is_err()),
                }
                let saved = matches!(change, "replace" | "adopt");
                assert_eq!(
                    *commits.borrow(),
                    [(before + 1, saved, Some("unchecked".to_string()))],
                    "{account} {change}"
                );
                drop(storage);
                cleanup(&path);
            }
        }
    }

    // Keep: an answer describes the key it was given for. Whatever Echo went through before it
    // reads another key in that place, the old answer must not end up on the new key.
    #[test]
    fn a_key_never_keeps_the_answer_another_key_got() {
        let id = ProviderId::GroqWhisperTurbo;
        let mut wrong = Vec::new();
        for case in [
            "read denied",
            "refused",
            "status not saved",
            "save not verified",
            "first save not verified",
            "first save failed",
            "removal not recorded",
            "same key after a denied read",
            "same key after a failed save",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            let storage = initialized(&path);
            let store = CountingStore::default();
            let mut service = CredentialService::new(store.clone());
            let outside = |key: &str| store.write(service_name(), id, key).unwrap();
            let reject_metadata = |reject: bool| {
                let sql = if reject {
                    "CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'fixture'); END;"
                } else {
                    "DROP TRIGGER reject_metadata;"
                };
                let database = rusqlite::Connection::open(&path).unwrap();
                database.execute_batch(sql).unwrap();
            };
            service.save(&storage, id, "synthetic-1", |_| {}).unwrap();
            let key = service.resolve(&storage, id, |_| {}).unwrap();
            let valid = service.record_status(&storage, key.reference(), KeyStatus::Valid, |_| {});
            assert_eq!(valid, Ok(true));
            if case.starts_with("first") {
                // Echo has just started and has not read the key yet.
                service = CredentialService::new(store.clone());
            }
            match case {
                "read denied" | "same key after a denied read" => {
                    store.deny_reads(true);
                    assert!(service.resolve(&storage, id, |_| {}).is_err());
                    store.deny_reads(false);
                }
                "refused" => {
                    assert!(key.refuse(|key| {
                        service
                            .record_status(&storage, key, KeyStatus::Invalid, |_| {})
                            .unwrap();
                    }));
                }
                "status not saved" => {
                    outside("synthetic-2");
                    reject_metadata(true);
                    assert!(service.resolve(&storage, id, |_| {}).is_err());
                    reject_metadata(false);
                }
                "save not verified" | "first save not verified" => {
                    let denied = store.clone();
                    store.0.lock().unwrap().before_write =
                        Some(Box::new(move || denied.deny_reads(true)));
                    assert!(service.save(&storage, id, "synthetic-2", |_| {}).is_err());
                    store.deny_reads(false);
                    // Nobody may read the key again before Echo closes.
                    if status(&storage, id.account()).as_deref() != Some("unchecked") {
                        wrong.push((case, "before the next read"));
                    }
                }
                "first save failed" | "same key after a failed save" => {
                    store.0.lock().unwrap().fail_write = true;
                    assert!(service.save(&storage, id, "synthetic-2", |_| {}).is_err());
                    store.0.lock().unwrap().fail_write = false;
                }
                _ => {
                    reject_metadata(true);
                    let removed = service.remove(&storage, id, |_| {});
                    assert_eq!(removed, Ok(DeleteOutcome::Unconfirmed));
                    reject_metadata(false);
                }
            }
            let same = case.starts_with("same");
            if !same {
                outside("synthetic-2");
            }
            let key = service.resolve(&storage, id, |_| {}).unwrap();
            assert_eq!(key.as_str() == "synthetic-1", same);
            let expected = if same { "valid" } else { "unchecked" };
            if status(&storage, id.account()).as_deref() != Some(expected) {
                wrong.push((case, "after the next read"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    // Keep: the selected item is the only one Echo opens. A missing one never sends Echo to the
    // other account, and the settings row keeps describing the speech account.
    #[test]
    fn a_groq_selection_directs_every_key_operation_to_its_own_item() {
        const POLISH: &str = "app.echostt.desktop.polish";
        let groq = ProviderId::GroqWhisperTurbo;
        let path = test_database("echo-credential-selected");
        let storage = initialized(&path);
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        service
            .save(&storage, groq, "synthetic-speech", |_| {})
            .unwrap();
        set_status(&storage, groq.account(), "valid");
        let physical = || -> serde_json::Value {
            let row: String = rusqlite::Connection::open(&path)
                .unwrap()
                .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
                .unwrap();
            let row: serde_json::Value = serde_json::from_str(&row).unwrap();
            serde_json::json!([row["providerKeySaved"], row["providerKeyStatuses"]])
        };
        let original = physical();
        store
            .write_item(POLISH, "polish-groq", "synthetic-legacy")
            .unwrap();
        let saved = || service.presence(&storage.read_settings().unwrap().settings)[groq.as_str()];
        let read = || {
            let key = service.resolve(&storage, groq, |_| {});
            key.map(|key| key.as_str().to_owned())
        };
        assert_eq!(read().as_deref(), Ok("synthetic-speech"));

        crate::storage::test_support::select_groq_row(&path, "legacy", Some((true, "invalid")));
        assert_eq!(status(&storage, groq.account()).as_deref(), Some("invalid"));
        assert_eq!(read().as_deref(), Ok("synthetic-legacy"));
        assert_eq!(
            service.remove(&storage, groq, |_| {}),
            Ok(DeleteOutcome::Deleted)
        );
        assert!(!saved(), "a missing selected item fell back");
        assert_eq!(
            status(&storage, groq.account()).as_deref(),
            Some("unchecked")
        );
        store.reset_calls();
        assert_eq!(read(), Err(missing_key()));
        assert!(store.calls().is_empty());
        assert_eq!(
            service.find(&storage, groq, |_| {}),
            Ok(FindOutcome::NotFound)
        );
        service
            .save(&storage, groq, "synthetic-new", |_| {})
            .unwrap();
        assert!(saved());
        {
            let values = &store.0.lock().unwrap().values;
            let item = |service: &str, account: &str| {
                values[&(service.to_string(), account.to_string())].clone()
            };
            assert_eq!(item(service_name(), groq.account()), "synthetic-speech");
            assert_eq!(item(POLISH, "polish-groq"), "synthetic-new");
        }
        assert_eq!(physical(), original);

        crate::storage::test_support::select_groq_row(&path, "speech", None);
        assert_eq!(status(&storage, groq.account()).as_deref(), Some("valid"));
        assert_eq!(read().as_deref(), Ok("synthetic-speech"));
        drop(storage);
        cleanup(&path);
    }

    // Keep: a marker commit that loses a revision race is retried without a second OS deletion.
    #[test]
    fn a_retired_deletion_survives_a_competing_settings_save() {
        let path = test_database("echo-credential-retired-race");
        let storage = std::sync::Arc::new(initialized(&path));
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        let account = retired::ACCOUNTS[0];
        store
            .write_item(service_name(), account, "synthetic-retired")
            .unwrap();
        storage.set_provider_key_saved(account, true).unwrap();
        store.reset_calls();
        let racing = std::sync::Arc::clone(&storage);
        store.0.lock().unwrap().before_delete = Some(Box::new(move || {
            let revision = racing.read_settings().unwrap().revision;
            let patch = serde_json::from_value(serde_json::json!({"restoreClipboard": false}));
            racing.update_settings(revision, patch.unwrap()).unwrap();
        }));
        assert_eq!(
            service.remove_retired(&storage, account, |_| {}),
            Ok(DeleteOutcome::Deleted)
        );
        assert_eq!(store.calls(), ["construct", "delete"]);
        let settings = storage.read_settings().unwrap().settings;
        assert!(!settings.restore_clipboard);
        assert_ne!(settings.provider_key_saved.get(account), Some(&true));
        drop(service);
        drop(storage);
        cleanup(&path);
    }

    #[test]
    fn a_removal_names_a_known_account_and_reports_a_missing_current_key() {
        let path = test_database("echo-credential-remove-ids");
        let storage = initialized(&path);
        let store = CountingStore::default();
        store
            .0
            .lock()
            .unwrap()
            .deletions
            .extend([Ok(DeleteOutcome::Unconfirmed), Ok(DeleteOutcome::NotFound)]);
        let service = CredentialService::new(store.clone());
        // A current key goes through the editor, which looks at it first.
        let current = ProviderId::ALL.map(ProviderId::as_str);
        for id in [
            ["elevenlabs-scribe-v2", "openai", "", "polish-groq"],
            current,
        ]
        .concat()
        {
            let refused = service.remove_retired(&storage, id, |_| panic!("{id} changed settings"));
            assert!(refused.is_err(), "{id}");
        }
        assert!(store.calls().is_empty());
        let provider = ProviderId::OpenAiTranscribe;
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        // The second attempt confirms the first deletion. The key is then missing.
        for expected in [DeleteOutcome::Deleted, DeleteOutcome::NotFound] {
            assert_eq!(service.remove(&storage, provider, |_| {}), Ok(expected));
            assert!(!marker(&storage, provider));
        }
        drop(storage);
        cleanup(&path);
    }

    #[test]
    fn credentials_failures_preserve_metadata_and_never_compensate_os_mutations() {
        for failure in [
            "write",
            "verification",
            "delete",
            "metadata-save",
            "metadata-delete",
            "metadata-missing",
        ] {
            let path = test_database("echo-credential-failure");
            let storage = initialized(&path);
            let provider = ProviderId::GroqWhisperTurbo;
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            let previous = matches!(failure, "delete" | "metadata-delete" | "metadata-missing");
            if previous {
                service
                    .save(&storage, provider, "synthetic-fixture", |_| {})
                    .unwrap();
            }
            if failure == "metadata-missing" {
                store.delete(service_name(), provider).unwrap();
            }
            {
                let mut state = store.0.lock().unwrap();
                state.fail_write = failure == "write";
                state.lose_write = failure == "verification";
                state.fail_delete = failure == "delete";
            }
            if failure.starts_with("metadata") {
                rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'private database detail'); END;").unwrap();
            }
            store.reset_calls();
            let publish =
                |_: &crate::storage::SettingsUpdate| panic!("failed mutation published success");
            let error = if failure == "metadata-missing" {
                service.resolve(&storage, provider, publish).unwrap_err()
            } else if failure == "metadata-delete" {
                // The key is gone, so the failure may not read as a key that is still there.
                let removed = service.remove(&storage, provider, publish);
                assert_eq!(removed, Ok(DeleteOutcome::Unconfirmed));
                String::new()
            } else if previous {
                service
                    .remove(&storage, provider, publish)
                    .unwrap_err()
                    .to_string()
            } else {
                service
                    .save(&storage, provider, "synthetic-fixture", publish)
                    .unwrap_err()
            };
            assert!(!error.contains("private"));
            assert!(!error.contains("synthetic"));
            assert_eq!(
                storage.read_settings().unwrap().settings.provider_key_saved[provider.account()],
                previous
            );
            let expected = match failure {
                "write" => edited(&["write"]),
                "verification" | "metadata-save" => edited(&["write", "read"]),
                "metadata-missing" => vec!["construct", "read"],
                _ => edited(&["delete"]),
            };
            assert_eq!(store.calls(), expected);
            drop(storage);
            cleanup(&path);
        }
    }

    // Keep: a dictation that needs the key waits through settings publication without blocking
    // other providers. Two edits never compete, because the editor runs one at a time.
    #[test]
    fn credentials_provider_lock_covers_mutation_metadata_and_publication() {
        use std::sync::{mpsc, Arc};
        // Scribe v3 takes the lock of the account its key is saved under.
        for provider in [ProviderId::GroqWhisperTurbo, ProviderId::ElevenLabsScribeV3] {
            let path = test_database("echo-credential-lock");
            let storage = Arc::new(initialized(&path));
            let store = CountingStore::default();
            let service = Arc::new(CredentialService::new(store.clone()));
            let (published, publication) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let saving = {
                let service = Arc::clone(&service);
                let storage = Arc::clone(&storage);
                std::thread::spawn(move || {
                    service.save(&storage, provider, "synthetic-fixture", |_| {
                        published.send(()).unwrap();
                        released.recv().unwrap();
                    })
                })
            };
            publication.recv().unwrap();
            let (started, starting) = mpsc::channel();
            let (finished, completion) = mpsc::channel();
            let resolving = {
                let service = Arc::clone(&service);
                let storage = Arc::clone(&storage);
                std::thread::spawn(move || {
                    started.send(()).unwrap();
                    let result = service.resolve(&storage, provider, |_| {});
                    finished.send(()).unwrap();
                    result
                })
            };
            starting.recv().unwrap();
            let other = ProviderId::OpenAiTranscribe;
            store
                .write(service_name(), other, "synthetic-other")
                .unwrap();
            assert_eq!(
                service.find(&storage, other, |_| {}),
                Ok(FindOutcome::Found)
            );
            let busy = service.save(&storage, other, "synthetic-late", |_| {});
            assert_eq!(busy, Err("busy".into()));
            let resolution_waited = completion
                .recv_timeout(std::time::Duration::from_millis(30))
                .is_err();
            release.send(()).unwrap();
            saving.join().unwrap().unwrap();
            assert_eq!(resolving.join().unwrap().unwrap(), "synthetic-fixture");
            assert!(
                resolution_waited,
                "resolution overtook the pending save publication"
            );
            let markers = storage.read_settings().unwrap().settings.provider_key_saved;
            assert!(markers[provider.account()] && markers[other.account()]);
            drop(storage);
            cleanup(&path);
        }
    }

    // Keep: Scribe v3 uses the item and the marker Echo saved for Scribe v2, whichever build
    // saved them. A second item would ask for the key again and could leave a removed key
    // behind.
    #[test]
    fn credentials_scribe_v3_uses_the_scribe_v2_item_and_leaves_other_accounts_alone() {
        const ITEM: &str = "elevenlabs-scribe-v2";
        let scribe = ProviderId::ElevenLabsScribeV3;
        for saved_before in [false, true] {
            let path = test_database("echo-credential-shared");
            let storage = initialized(&path);
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            let items = || store.0.lock().unwrap().values.clone();
            service
                .save(
                    &storage,
                    ProviderId::DeepgramNova3,
                    "synthetic-other",
                    |_| {},
                )
                .unwrap();
            let other = items();
            let present = |expected: bool| {
                let presence = service.presence(&storage.read_settings().unwrap().settings);
                for id in ProviderId::ALL {
                    let saved = (id == scribe && expected) || id == ProviderId::DeepgramNova3;
                    assert_eq!(presence[id.as_str()], saved, "{}", id.as_str());
                }
            };
            if saved_before {
                store
                    .write_item(service_name(), ITEM, "synthetic-fixture")
                    .unwrap();
                storage.set_provider_key_saved(ITEM, true).unwrap();
            } else {
                service
                    .save(&storage, scribe, "synthetic-fixture", |_| {})
                    .unwrap();
            }
            let mut both = other.clone();
            both.insert(
                (service_name().into(), ITEM.into()),
                "synthetic-fixture".into(),
            );
            assert_eq!(items(), both);
            present(true);
            assert_eq!(
                service.resolve(&storage, scribe, |_| {}).unwrap(),
                "synthetic-fixture"
            );
            assert_eq!(
                service.find(&storage, scribe, |_| panic!("saved marker republished")),
                Ok(FindOutcome::AlreadySaved)
            );
            service.remove(&storage, scribe, |_| {}).unwrap();
            assert_eq!(items(), other);
            present(false);
            store
                .write_item(service_name(), ITEM, "synthetic-found")
                .unwrap();
            assert_eq!(
                service.find(&storage, scribe, |_| {}),
                Ok(FindOutcome::Found)
            );
            present(true);
            assert_eq!(
                service.resolve(&storage, scribe, |_| {}).unwrap(),
                "synthetic-found"
            );
            drop(storage);
            cleanup(&path);
        }
    }

    fn marker(storage: &crate::storage::EchoStorage, provider: ProviderId) -> bool {
        storage.read_settings().unwrap().settings.provider_key_saved[provider.account()]
    }

    fn stored(store: &CountingStore, provider: ProviderId) -> Option<String> {
        store
            .0
            .lock()
            .unwrap()
            .values
            .get(&(service_name().into(), provider.account().into()))
            .cloned()
    }

    // Keep: real SQLite commits prove adoption publishes only after the marker is durable.
    #[test]
    fn credentials_find_adopts_a_valid_item_and_commits_before_publication() {
        for provider in ProviderId::ALL {
            let path = test_database("echo-credential-find");
            let storage = initialized(&path);
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            store
                .write(service_name(), provider, "  synthetic-fixture  ")
                .unwrap();
            store.reset_calls();
            let publications = std::cell::Cell::new(0);
            assert_eq!(
                service.find(&storage, provider, |update| {
                    assert!(marker(&storage, provider));
                    assert!(update.current.settings.provider_key_saved[provider.account()]);
                    publications.set(publications.get() + 1);
                }),
                Ok(FindOutcome::Found)
            );
            assert_eq!(publications.get(), 1);
            assert_eq!(store.calls(), ["construct", "read"]);
            assert_eq!(
                stored(&store, provider).as_deref(),
                Some("  synthetic-fixture  ")
            );
            for other in ProviderId::ALL
                .into_iter()
                .filter(|other| other.account() != provider.account())
            {
                assert!(!marker(&storage, other));
            }
            assert_eq!(
                service
                    .resolve(&storage, provider, |_| panic!("adopted marker republished"))
                    .unwrap(),
                "synthetic-fixture"
            );
            drop(storage);
            cleanup(&path);
        }
    }

    #[test]
    fn credentials_find_without_an_adoptable_item_changes_neither_metadata_nor_store() {
        for item in ["missing", "empty", "oversize", "denied"] {
            let path = test_database("echo-credential-find-none");
            let storage = initialized(&path);
            let provider = ProviderId::GroqWhisperTurbo;
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            let value = match item {
                "empty" => Some(" \t\n ".to_string()),
                "oversize" => Some("x".repeat(MAX_API_KEY_BYTES + 1)),
                "denied" => Some("synthetic-fixture".to_string()),
                _ => None,
            };
            if let Some(value) = &value {
                store.write(service_name(), provider, value).unwrap();
            }
            store.deny_reads(item == "denied");
            store.reset_calls();
            let before = storage.read_settings().unwrap().revision;
            let outcome = service
                .find(&storage, provider, |_| {
                    panic!("{item} item published metadata")
                })
                .unwrap();
            assert_eq!(
                outcome,
                match item {
                    "missing" => FindOutcome::NotFound,
                    "denied" => FindOutcome::Unavailable,
                    _ => FindOutcome::Invalid,
                }
            );
            assert_eq!(store.calls(), ["construct", "read"]);
            assert_eq!(stored(&store, provider), value);
            assert_eq!(storage.read_settings().unwrap().revision, before);
            assert!(!marker(&storage, provider));
            drop(storage);
            cleanup(&path);
        }
    }

    #[test]
    fn credentials_find_commit_failure_is_save_failed_without_publication() {
        let path = test_database("echo-credential-find-metadata");
        let storage = initialized(&path);
        let provider = ProviderId::GroqWhisperTurbo;
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        store
            .write(service_name(), provider, "synthetic-fixture")
            .unwrap();
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'private database detail'); END;").unwrap();
        store.reset_calls();
        let outcome = service.find(&storage, provider, |_| {
            panic!("failed adoption published success")
        });
        assert_eq!(outcome, Ok(FindOutcome::SaveFailed));
        assert_eq!(
            serde_json::to_value(outcome.unwrap()).unwrap(),
            serde_json::json!("save_failed")
        );
        assert!(!marker(&storage, provider));
        assert_eq!(store.calls(), ["construct", "read"]);
        assert_eq!(
            stored(&store, provider).as_deref(),
            Some("synthetic-fixture")
        );
        drop(storage);
        cleanup(&path);
    }

    #[test]
    fn credentials_find_settings_read_failure_is_a_distinct_error_before_any_store_access() {
        let path = test_database("echo-credential-find-settings");
        let storage = initialized(&path);
        let provider = ProviderId::GroqWhisperTurbo;
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        store
            .write(service_name(), provider, "synthetic-fixture")
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE settings;")
            .unwrap();
        store.reset_calls();
        let error = service
            .find(&storage, provider, |_| {
                panic!("unreadable settings published")
            })
            .unwrap_err();
        assert_eq!(error, search_error());
        assert_ne!(error, metadata_error());
        assert!(!error.contains("found"));
        assert!(store.calls().is_empty());
        drop(storage);
        cleanup(&path);
    }

    // Keep: a saved marker short-circuits before any entry is constructed, including after a lost item.
    #[test]
    fn credentials_find_respects_saved_markers_removal_and_lost_items() {
        let path = test_database("echo-credential-find-marker");
        let storage = initialized(&path);
        let provider = ProviderId::GroqWhisperTurbo;
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        store.deny_reads(true);
        store.reset_calls();
        assert_eq!(
            service.find(&storage, provider, |_| panic!("saved marker republished")),
            Ok(FindOutcome::AlreadySaved)
        );
        assert!(store.calls().is_empty());
        store.deny_reads(false);
        service.remove(&storage, provider, |_| {}).unwrap();
        store.reset_calls();
        assert_eq!(
            service.find(&storage, provider, |_| panic!("removal adopted metadata")),
            Ok(FindOutcome::NotFound)
        );
        assert_eq!(store.calls(), ["construct", "read"]);
        // A crash after OS deletion but before the marker commit leaves a true marker without an item.
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        store.delete(service_name(), provider).unwrap();
        store.reset_calls();
        assert_eq!(
            service.find(&storage, provider, |_| panic!("lost item republished")),
            Ok(FindOutcome::AlreadySaved)
        );
        assert!(store.calls().is_empty());
        assert!(marker(&storage, provider));
        assert_eq!(
            service.resolve(&storage, provider, |_| {}).unwrap_err(),
            missing_key()
        );
        assert!(!marker(&storage, provider));
        store.reset_calls();
        assert_eq!(
            service.find(&storage, provider, |_| panic!("missing item published")),
            Ok(FindOutcome::NotFound)
        );
        assert_eq!(store.calls(), ["construct", "read"]);
        drop(storage);
        cleanup(&path);
    }

    // Keep: a search waits through a pending removal publication without blocking other providers.
    #[test]
    fn credentials_find_waits_on_the_provider_lock() {
        use std::sync::{mpsc, Arc};
        let path = test_database("echo-credential-find-lock");
        let storage = Arc::new(initialized(&path));
        let store = CountingStore::default();
        let service = Arc::new(CredentialService::new(store.clone()));
        let provider = ProviderId::GroqWhisperTurbo;
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        store.reset_calls();
        let (published, publication) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let removing = {
            let service = Arc::clone(&service);
            let storage = Arc::clone(&storage);
            std::thread::spawn(move || {
                service.remove(&storage, provider, |_| {
                    published.send(()).unwrap();
                    released.recv().unwrap();
                })
            })
        };
        publication.recv().unwrap();
        let (started, starting) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        let finding = {
            let service = Arc::clone(&service);
            let storage = Arc::clone(&storage);
            std::thread::spawn(move || {
                started.send(()).unwrap();
                let result = service.find(&storage, provider, |_| {});
                finished.send(()).unwrap();
                result
            })
        };
        starting.recv().unwrap();
        assert_eq!(
            service.find(&storage, ProviderId::OpenAiTranscribe, |_| {}),
            Ok(FindOutcome::NotFound)
        );
        let search_waited = completion
            .recv_timeout(std::time::Duration::from_millis(30))
            .is_err();
        let before_release = store.calls();
        release.send(()).unwrap();
        removing.join().unwrap().unwrap();
        assert_eq!(finding.join().unwrap(), Ok(FindOutcome::NotFound));
        assert!(
            search_waited,
            "search overtook the pending removal publication"
        );
        assert_eq!(before_release, edited(&["delete", "read"]));
        assert_eq!(store.calls(), edited(&["delete", "read", "read"]));
        drop(storage);
        cleanup(&path);
    }

    #[test]
    fn credentials_service_uses_configured_desktop_identity() {
        assert_eq!(service_name(), "app.echostt.desktop");
    }

    #[test]
    fn credentials_presence_never_queries_the_store() {
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        for saved in [false, true] {
            for os_item in [false, true] {
                let mut settings = crate::storage::PersistedSettings::default();
                for provider in ProviderId::ALL {
                    settings
                        .provider_key_saved
                        .insert(provider.account().into(), saved);
                    if os_item {
                        store
                            .write(service_name(), provider, "synthetic-fixture")
                            .unwrap();
                    }
                }
                store.reset_calls();
                let present = service.presence(&settings);
                assert_eq!(present.len(), ProviderId::ALL.len());
                assert!(present.values().all(|value| *value == saved));
                assert!(
                    store.calls().is_empty(),
                    "presence accessed the credential store"
                );
            }
        }
    }

    // Keep: isolated processes prove environment values cannot supply credentials or presence.
    #[test]
    fn credentials_ignore_provider_environment_variables() {
        const CHILD: &str = "ECHO_FIXED_ENV_TEST_CHILD";
        const NAMES: [&str; 6] = [
            "GROQ_API_KEY",
            "OPENAI_API_KEY",
            "XAI_API_KEY",
            "ELEVENLABS_API_KEY",
            "DEEPGRAM_API_KEY",
            "MISTRAL_API_KEY",
        ];
        if std::env::var_os(CHILD).is_some() {
            let path = test_database("ignore-env");
            let storage = initialized(&path);
            let store = CountingStore::default();
            let service = CredentialService::new(store.clone());
            let settings = storage.read_settings().unwrap().settings;
            assert!(service.presence(&settings).values().all(|present| !present));
            for provider in ProviderId::ALL {
                assert_eq!(
                    service.resolve(&storage, provider, |_| panic!(
                        "environment changed metadata"
                    )),
                    Err(missing_key())
                );
            }
            assert!(store.calls().is_empty());
            drop(storage);
            cleanup(&path);
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        clear_child_environment(&mut child).env(CHILD, "1").args([
            "--exact",
            "services::credentials::tests::credentials_ignore_provider_environment_variables",
        ]);
        for name in NAMES {
            child.env(name, "<redacted>");
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "environment isolation failed: {stdout}"
        );
        assert!(stdout.contains("test result: ok. 1 passed;"));
    }

    #[test]
    fn api_keys_are_trimmed_and_bounded() {
        assert_eq!(validate_api_key("  test-key  "), Ok("test-key"));
        assert!(validate_api_key("   ").is_err());
        assert!(validate_api_key(&"x".repeat(MAX_API_KEY_BYTES + 1)).is_err());
    }
    // Keep: pin native backend selection without constructing an OS credential entry.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_build_uses_the_native_keychain_backend() {
        let store = CountingStore::default();
        let _service = CredentialService::new(store.clone());
        assert!(keyring::default::default_credential_builder()
            .as_any()
            .is::<keyring::macos::MacCredentialBuilder>());
        assert!(store.calls().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_build_uses_the_secret_service_backend() {
        let store = CountingStore::default();
        let _service = CredentialService::new(store.clone());
        assert!(keyring::default::default_credential_builder()
            .as_any()
            .is::<keyring::secret_service::SsCredentialBuilder>());
        assert!(store.calls().is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_build_uses_the_native_credential_backend() {
        let store = CountingStore::default();
        let _service = CredentialService::new(store.clone());
        assert!(keyring::default::default_credential_builder()
            .as_any()
            .is::<keyring::windows::WinCredentialBuilder>());
        assert!(store.calls().is_empty());
    }
}
