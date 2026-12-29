//! Saved-key metadata: the item a Groq key is in, and what native code knows about each key.
//!
//! The settings row always describes the speech items, which is what a 0.5.2 build reads. The
//! `provider_credentials` table holds the rest, and that build ignores it. Nothing derived from a
//! key is stored in either place.

use rusqlite::{params, Connection, Transaction};

use super::models::{
    SettingsEnvelope, SettingsField, SettingsPatch, SettingsUpdate, StorageError, StorageResult,
};
use super::{settings, EchoStorage};
use crate::providers::keys::{GroqSlot, KeyAddress};

const UNREADABLE: StorageError = StorageError::Validation("providerCredentials");

/// What the provider last said about a saved key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyStatus {
    Unchecked,
    Valid,
    Invalid,
}

impl KeyStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Valid => "valid",
            Self::Invalid => "invalid",
        }
    }
    fn parse(value: &str) -> StorageResult<Self> {
        [Self::Unchecked, Self::Valid, Self::Invalid]
            .into_iter()
            .find(|status| status.as_str() == value)
            .ok_or(UNREADABLE)
    }
}

/// A change to what Echo records about one key. `None` leaves that half as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KeyRecord {
    pub saved: Option<bool>,
    pub status: Option<KeyStatus>,
}

impl KeyRecord {
    /// The item was written, adopted or removed, so an earlier answer no longer describes it.
    pub(crate) const fn item(saved: bool) -> Self {
        Self {
            saved: Some(saved),
            status: Some(KeyStatus::Unchecked),
        }
    }
    /// The item is there. A key Echo already knew keeps its answer, and any other one starts
    /// without one.
    pub(crate) const fn present() -> Self {
        Self {
            saved: Some(true),
            status: None,
        }
    }
    pub(crate) const fn checked(status: KeyStatus) -> Self {
        Self {
            saved: None,
            status: Some(status),
        }
    }
}

/// Metadata of an item the settings row does not describe.
type Metadata = (bool, KeyStatus);

struct Selection {
    slot: GroqSlot,
    /// Metadata of the correction item. The speech item keeps its own in the settings row.
    legacy: Option<Metadata>,
}

#[derive(Default)]
struct Rows {
    groq: Option<Selection>,
    anthropic: Option<Metadata>,
}

/// The persisted Groq choice and the Anthropic key's metadata. A row Echo does not understand
/// is an error, never a guess at which account to use.
fn rows(connection: &Connection) -> StorageResult<Rows> {
    let mut found = Rows::default();
    let mut statement =
        connection.prepare("SELECT provider,slot,saved,status FROM provider_credentials")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let text = |index| row.get::<_, String>(index).map_err(|_| UNREADABLE);
        let saved: Option<i64> = row.get(2).map_err(|_| UNREADABLE)?;
        let status: Option<String> = row.get(3).map_err(|_| UNREADABLE)?;
        let metadata = match (saved, status.as_deref()) {
            (None, None) => None,
            (Some(saved @ (0 | 1)), Some(status)) => Some((saved == 1, KeyStatus::parse(status)?)),
            _ => return Err(UNREADABLE),
        };
        let slot = match (text(0)?.as_str(), text(1)?.as_str(), metadata) {
            ("groq", "speech", None) => GroqSlot::Speech,
            ("groq", "legacy", Some(_)) => GroqSlot::Legacy,
            ("anthropic", "legacy", Some(_)) => {
                found.anthropic = metadata;
                continue;
            }
            _ => return Err(UNREADABLE),
        };
        found.groq = Some(Selection {
            slot,
            legacy: metadata,
        });
    }
    Ok(found)
}

/// The settings the app uses, from the stored row: Groq's entries describe the selected item,
/// and the Anthropic marker comes from its own table. The result is never written back.
pub(super) fn project(
    connection: &Connection,
    mut stored: SettingsEnvelope,
) -> StorageResult<SettingsEnvelope> {
    let rows = rows(connection)?;
    stored.settings.anthropic_key_saved = rows.anthropic.is_some_and(|(saved, _)| saved);
    let Some(selection) = rows.groq else {
        return Ok(stored);
    };
    stored.settings.groq_slot = Some(selection.slot);
    if let Some((saved, status)) = selection.legacy {
        let groq = KeyAddress::GroqSpeech.account();
        let settings = &mut stored.settings;
        settings.provider_key_saved.insert(groq.into(), saved);
        settings
            .provider_key_statuses
            .insert(groq.into(), status.as_str().into());
    }
    Ok(stored)
}

impl EchoStorage {
    /// Records what native code learned about the key at `address`, in one commit, and returns
    /// the settings to publish. `None` means nothing changed.
    ///
    /// `admitted` runs inside the transaction. When it answers false, the key changed since the
    /// caller learned this, and nothing is written. Only a revision conflict is retried, so a
    /// competing settings change is kept.
    pub(crate) fn record_key(
        &self,
        address: KeyAddress,
        record: KeyRecord,
        admitted: impl Fn() -> bool,
    ) -> StorageResult<Option<SettingsUpdate>> {
        self.record_key_with(|expected| self.commit_key(expected, address, record, &admitted))
    }

    fn record_key_with(
        &self,
        mut commit: impl FnMut(u64) -> StorageResult<Option<SettingsUpdate>>,
    ) -> StorageResult<Option<SettingsUpdate>> {
        loop {
            match commit(self.read_settings()?.revision) {
                Err(StorageError::RevisionConflict { .. }) => continue,
                result => return result,
            }
        }
    }

    fn commit_key(
        &self,
        expected_revision: u64,
        address: KeyAddress,
        record: KeyRecord,
        admitted: impl Fn() -> bool,
    ) -> StorageResult<Option<SettingsUpdate>> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let previous = settings::read(&transaction)?;
        settings::ensure_revision(expected_revision, previous.revision)?;
        if !admitted() {
            return Ok(None);
        }
        let staged = if address.is_correction_item() {
            let rows = rows(&transaction)?;
            let (row, known) = if address == KeyAddress::Anthropic {
                let known = rows.anthropic.unwrap_or((false, KeyStatus::Unchecked));
                (CredentialRow::Anthropic, known)
            } else {
                // Echo keeps metadata for this item only while both features use it.
                let Some(known) = rows.groq.and_then(|choice| choice.legacy) else {
                    return Ok(None);
                };
                (CredentialRow::Groq(GroqSlot::Legacy), known)
            };
            let next = next(known, record);
            if next == known {
                return Ok(None);
            }
            stage_row(&transaction, previous, row, Some(next))?
        } else {
            let Some(patch) = speech_patch(&previous, address.account(), record) else {
                return Ok(None);
            };
            settings::stage(&transaction, expected_revision, patch)?
        };
        transaction.commit()?;
        Ok(Some(self.finish(&connection, staged)))
    }

    /// Makes both features use one Groq item. The choice and that item's metadata commit
    /// together with a settings revision. `legacy` is needed only for the correction item.
    pub(crate) fn select_groq(
        &self,
        expected_revision: u64,
        slot: GroqSlot,
        legacy: Option<Metadata>,
    ) -> StorageResult<SettingsUpdate> {
        if (slot == GroqSlot::Legacy) != legacy.is_some() {
            return Err(StorageError::Validation("groqSlot"));
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let previous = settings::read(&transaction)?;
        settings::ensure_revision(expected_revision, previous.revision)?;
        let staged = stage_row(&transaction, previous, CredentialRow::Groq(slot), legacy)?;
        transaction.commit()?;
        Ok(self.finish(&connection, staged))
    }
}

/// What Echo knows about a key after `record`. An answer never carries over to a key that was
/// not saved before.
fn next((saved, status): Metadata, record: KeyRecord) -> Metadata {
    let kept = if saved || record.saved != Some(true) {
        status
    } else {
        KeyStatus::Unchecked
    };
    (record.saved.unwrap_or(saved), record.status.unwrap_or(kept))
}

/// The part of `record` that differs from the stored row. An account without metadata has no
/// saved key and was never checked.
fn speech_patch(
    stored: &SettingsEnvelope,
    account: &str,
    record: KeyRecord,
) -> Option<SettingsPatch> {
    let settings = &stored.settings;
    let saved = settings.provider_key_saved.get(account) == Some(&true);
    let status = settings
        .provider_key_statuses
        .get(account)
        .map_or(KeyStatus::Unchecked.as_str(), String::as_str);
    let known = (saved, KeyStatus::parse(status).ok()?);
    let next = next(known, record);
    if next == known {
        return None;
    }
    Some(SettingsPatch {
        provider_key_saved: (next.0 != saved).then(|| [(account.into(), next.0)].into()),
        provider_key_statuses: (next.1 != known.1)
            .then(|| [(account.into(), next.1.as_str().into())].into()),
        ..Default::default()
    })
}

/// The two rows of `provider_credentials`. The Groq row also holds the choice of item.
#[derive(Clone, Copy)]
enum CredentialRow {
    Groq(GroqSlot),
    Anthropic,
}

fn stage_row(
    transaction: &Transaction<'_>,
    stored: SettingsEnvelope,
    row: CredentialRow,
    metadata: Option<Metadata>,
) -> StorageResult<settings::StagedUpdate> {
    let previous = project(transaction, stored.clone())?;
    let (provider, slot) = match row {
        CredentialRow::Groq(GroqSlot::Speech) => ("groq", "speech"),
        CredentialRow::Groq(GroqSlot::Legacy) => ("groq", "legacy"),
        CredentialRow::Anthropic => ("anthropic", "legacy"),
    };
    transaction.execute(
        "INSERT OR REPLACE INTO provider_credentials(provider,slot,saved,status)
         VALUES(?1,?2,?3,?4)",
        params![
            provider,
            slot,
            metadata.map(|(saved, _)| saved),
            metadata.map(|(_, status)| status.as_str())
        ],
    )?;
    let current = settings::write(transaction, stored.revision + 1, stored.settings)?;
    let current = project(transaction, current)?;
    let mut changed_fields = Vec::new();
    if previous.settings.provider_key_saved != current.settings.provider_key_saved {
        changed_fields.push(SettingsField::ProviderKeySaved);
    }
    if previous.settings.provider_key_statuses != current.settings.provider_key_statuses {
        changed_fields.push(SettingsField::ProviderKeyStatuses);
    }
    Ok(settings::StagedUpdate {
        history_revision: super::history::history_revision(transaction)?,
        previous,
        current,
        changed_fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::keys::KeyProvider;
    use crate::storage::test_support::{cleanup, initialized, status_patch, test_database};

    const GROQ: &str = "groq-whisper-turbo";

    fn groq(settings: &SettingsEnvelope) -> (bool, Option<&str>) {
        let settings = &settings.settings;
        (
            settings.provider_key_saved[GROQ],
            settings.provider_key_statuses.get(GROQ).map(String::as_str),
        )
    }

    // Keep: a check that finishes while another window saves a setting must keep both. Any other
    // failure is the caller's to report, and nothing may be written for it.
    #[test]
    fn a_key_record_retries_only_revision_conflicts_against_the_current_row() {
        let path = test_database("key-record-conflict");
        let storage = initialized(&path);
        let valid = KeyRecord::checked(KeyStatus::Valid);
        let mut attempts = 0;
        let update = storage
            .record_key_with(|expected| {
                attempts += 1;
                if attempts == 1 {
                    let patch = SettingsPatch {
                        debug_logging_enabled: Some(true),
                        ..Default::default()
                    };
                    storage.update_settings(expected, patch).unwrap();
                }
                storage.commit_key(expected, KeyAddress::GroqSpeech, valid, || true)
            })
            .unwrap()
            .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(groq(&update.current), (false, Some("valid")));
        assert!(update.current.settings.debug_logging_enabled);
        assert_eq!(update.changed_fields, [SettingsField::ProviderKeyStatuses]);

        let before = storage.read_settings().unwrap();
        attempts = 0;
        let failed = storage.record_key_with(|_| {
            attempts += 1;
            Err(StorageError::Database)
        });
        assert_eq!((failed.unwrap_err(), attempts), (StorageError::Database, 1));
        assert_eq!(storage.read_settings().unwrap(), before);
        drop(storage);
        cleanup(&path);
    }

    // Keep: a late answer describes a key Echo no longer uses. The fence is read inside the
    // transaction, so no replacement can land between the check and the write.
    #[test]
    fn a_key_record_is_fenced_and_writes_only_what_differs() {
        let path = test_database("key-record-fence");
        let storage = initialized(&path);
        let record =
            |address, record, admitted| storage.record_key(address, record, || admitted).unwrap();
        let before = storage.read_settings().unwrap();
        let valid = KeyRecord::checked(KeyStatus::Valid);
        assert!(record(KeyAddress::GroqSpeech, valid, false).is_none());
        // Without a choice of the Groq correction item Echo has no metadata to change for it.
        assert!(record(KeyAddress::GroqLegacy, KeyRecord::present(), true).is_none());
        assert!(record(KeyAddress::Anthropic, KeyRecord::present(), false).is_none());
        assert!(record(KeyAddress::GroqSpeech, KeyRecord::item(false), true).is_none());
        assert_eq!(storage.read_settings().unwrap(), before);

        let saved = record(KeyAddress::GroqSpeech, KeyRecord::item(true), true).unwrap();
        assert_eq!(saved.changed_fields, [SettingsField::ProviderKeySaved]);
        assert!(record(KeyAddress::GroqSpeech, KeyRecord::item(true), true).is_none());
        record(KeyAddress::GroqSpeech, valid, true).unwrap();
        let replaced = record(KeyAddress::GroqSpeech, KeyRecord::item(true), true).unwrap();
        assert_eq!(
            replaced.changed_fields,
            [SettingsField::ProviderKeyStatuses]
        );
        assert_eq!(groq(&replaced.current), (true, Some("unchecked")));
        assert_eq!(replaced.current.revision, replaced.previous.revision + 1);

        // A key that is there again keeps no answer from before Echo lost it.
        assert!(record(KeyAddress::GroqSpeech, KeyRecord::present(), true).is_none());
        record(KeyAddress::GroqSpeech, valid, true).unwrap();
        assert!(record(KeyAddress::GroqSpeech, KeyRecord::present(), true).is_none());
        let revision = storage.read_settings().unwrap().revision;
        let lost = SettingsPatch {
            provider_key_saved: Some([(GROQ.into(), false)].into()),
            ..Default::default()
        };
        storage.update_settings(revision, lost).unwrap();
        let found = record(KeyAddress::GroqSpeech, KeyRecord::present(), true).unwrap();
        assert_eq!(groq(&found.current), (true, Some("unchecked")));

        // The Anthropic marker survives a restart and never reaches the row 0.5.2 reads.
        let anthropic = |storage: &EchoStorage| {
            let settings = storage.read_settings().unwrap().settings;
            settings.key_saved_for(KeyProvider::Anthropic)
        };
        assert!(!anthropic(&storage));
        let speech = serde_json::to_value(&found.current.settings).unwrap();
        let update = record(KeyAddress::Anthropic, KeyRecord::present(), true).unwrap();
        assert!(update
            .current
            .settings
            .key_saved_for(KeyProvider::Anthropic));
        assert_eq!(update.current.revision, update.previous.revision + 1);
        assert_eq!(
            serde_json::to_value(&update.current.settings).unwrap(),
            speech
        );
        drop(storage);
        let storage = initialized(&path);
        assert!(anthropic(&storage));
        storage
            .record_key(KeyAddress::Anthropic, KeyRecord::item(false), || true)
            .unwrap()
            .unwrap();
        assert!(!anthropic(&storage));
        drop(storage);
        cleanup(&path);
    }

    // Keep: with the correction item chosen, what Echo learns about one item must never appear
    // on the other, and a failed or late choice must leave the route as it was.
    #[test]
    fn a_groq_choice_commits_with_its_metadata_and_keeps_both_items_apart() {
        let path = test_database("groq-choice");
        let storage = initialized(&path);
        let revision = storage.read_settings().unwrap().revision;
        storage
            .update_settings(revision, status_patch(GROQ, "invalid"))
            .unwrap();
        let before = storage.read_settings().unwrap();
        let legacy = Some((true, KeyStatus::Valid));
        for (revision, slot, metadata) in [
            (before.revision - 1, GroqSlot::Legacy, legacy),
            (before.revision, GroqSlot::Legacy, None),
            (before.revision, GroqSlot::Speech, legacy),
        ] {
            assert!(storage.select_groq(revision, slot, metadata).is_err());
            assert_eq!(storage.read_settings().unwrap(), before);
        }

        let chosen = storage
            .select_groq(before.revision, GroqSlot::Legacy, legacy)
            .unwrap();
        assert_eq!(groq(&chosen.previous), (false, Some("invalid")));
        assert_eq!(groq(&chosen.current), (true, Some("valid")));
        assert_eq!(chosen.current.revision, before.revision + 1);
        assert_eq!(
            chosen.changed_fields,
            [
                SettingsField::ProviderKeySaved,
                SettingsField::ProviderKeyStatuses
            ]
        );
        let record = |address, record| storage.record_key(address, record, || true).unwrap();
        let rejected = KeyRecord::checked(KeyStatus::Invalid);
        let update = record(KeyAddress::GroqLegacy, rejected).unwrap();
        assert_eq!(groq(&update.current), (true, Some("invalid")));
        // The speech item is still there for a 0.5.2 build, with its own answer.
        record(KeyAddress::GroqSpeech, KeyRecord::item(true)).unwrap();
        assert_eq!(
            groq(&storage.read_settings().unwrap()),
            (true, Some("invalid"))
        );
        let revision = storage.read_settings().unwrap().revision;
        let back = storage.select_groq(revision, GroqSlot::Speech, None);
        assert_eq!(groq(&back.unwrap().current), (true, Some("unchecked")));
        drop(storage);
        cleanup(&path);
    }
}
