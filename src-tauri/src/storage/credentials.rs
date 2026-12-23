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
            .ok_or(StorageError::Database)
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
    pub(crate) const fn checked(status: KeyStatus) -> Self {
        Self {
            saved: None,
            status: Some(status),
        }
    }
}

struct Selection {
    slot: GroqSlot,
    /// Metadata of the correction item. The speech item keeps its own in the settings row.
    legacy: Option<(bool, KeyStatus)>,
}

/// The persisted Groq choice. A row Echo does not understand is an error, never a guess at
/// which account to use.
fn selection(connection: &Connection) -> StorageResult<Option<Selection>> {
    let mut groq = None;
    let mut statement =
        connection.prepare("SELECT provider,slot,saved,status FROM provider_credentials")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        let slot: String = row.get(1)?;
        let saved: Option<i64> = row.get(2)?;
        let status: Option<String> = row.get(3)?;
        let metadata = match (saved, status.as_deref()) {
            (None, None) => None,
            (Some(saved @ (0 | 1)), Some(status)) => Some((saved == 1, KeyStatus::parse(status)?)),
            _ => return Err(StorageError::Database),
        };
        let slot = match (provider.as_str(), slot.as_str(), metadata) {
            ("groq", "speech", None) => GroqSlot::Speech,
            ("groq", "legacy", Some(_)) => GroqSlot::Legacy,
            ("anthropic", "legacy", Some(_)) => continue,
            _ => return Err(StorageError::Database),
        };
        groq = Some(Selection {
            slot,
            legacy: metadata,
        });
    }
    Ok(groq)
}

/// The settings the app uses, from the stored row: Groq's entries describe the selected item.
/// The result is never written back.
pub(super) fn project(
    connection: &Connection,
    mut stored: SettingsEnvelope,
) -> StorageResult<SettingsEnvelope> {
    let Some(selection) = selection(connection)? else {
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
        // Echo keeps metadata for the correction item only while both features use it.
        let staged = if address == KeyAddress::Anthropic {
            return Ok(None);
        } else if address == KeyAddress::GroqLegacy {
            let Some((saved, status)) = selection(&transaction)?.and_then(|s| s.legacy) else {
                return Ok(None);
            };
            let next = (
                record.saved.unwrap_or(saved),
                record.status.unwrap_or(status),
            );
            if next == (saved, status) {
                return Ok(None);
            }
            stage_selection(&transaction, previous, GroqSlot::Legacy, Some(next))?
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the shared key editor adds the caller")
    )]
    pub(crate) fn select_groq(
        &self,
        expected_revision: u64,
        slot: GroqSlot,
        legacy: Option<(bool, KeyStatus)>,
    ) -> StorageResult<SettingsUpdate> {
        if (slot == GroqSlot::Legacy) != legacy.is_some() {
            return Err(StorageError::Validation("groqSlot"));
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let previous = settings::read(&transaction)?;
        settings::ensure_revision(expected_revision, previous.revision)?;
        let staged = stage_selection(&transaction, previous, slot, legacy)?;
        transaction.commit()?;
        Ok(self.finish(&connection, staged))
    }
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
    let patch = SettingsPatch {
        provider_key_saved: record
            .saved
            .filter(|next| *next != saved)
            .map(|next| [(account.into(), next)].into()),
        provider_key_statuses: record
            .status
            .map(KeyStatus::as_str)
            .filter(|next| *next != status)
            .map(|next| [(account.into(), next.into())].into()),
        ..Default::default()
    };
    (patch.provider_key_saved.is_some() || patch.provider_key_statuses.is_some()).then_some(patch)
}

fn stage_selection(
    transaction: &Transaction<'_>,
    stored: SettingsEnvelope,
    slot: GroqSlot,
    legacy: Option<(bool, KeyStatus)>,
) -> StorageResult<settings::StagedUpdate> {
    let previous = project(transaction, stored.clone())?;
    let slot = match slot {
        GroqSlot::Speech => "speech",
        GroqSlot::Legacy => "legacy",
    };
    transaction.execute(
        "INSERT OR REPLACE INTO provider_credentials(provider,slot,saved,status)
         VALUES('groq',?1,?2,?3)",
        params![
            slot,
            legacy.map(|(saved, _)| saved),
            legacy.map(|(_, status)| status.as_str())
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
        // Without a choice of the correction items Echo has no metadata to change for them.
        assert!(record(KeyAddress::GroqLegacy, valid, true).is_none());
        assert!(record(KeyAddress::Anthropic, valid, true).is_none());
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
