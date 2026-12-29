use rusqlite::{params, Connection, Transaction};

use super::models::{
    PersistedSettings, SettingsEnvelope, SettingsField, SettingsPatch, SettingsUpdate,
    StorageError, StorageResult, SETTINGS_SCHEMA_VERSION,
};
use super::{EchoStorage, HostedMode, LanguageMode, LocalModel, TranscriptionSource};
use crate::providers::{retired, ProviderId};
use rusqlite::OptionalExtension;

fn marker(connection: &Connection) -> StorageResult<Option<String>> {
    Ok(connection
        .query_row(
            "SELECT value FROM schema_meta WHERE key='transcription_source'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

// Explicit model evidence is sticky, even after switching back to Q4 or Hosted.
// Once a locale exists, the original Apple format binds all three fields.
fn evidence(source: TranscriptionSource, model: LocalModel, locale: Option<&str>) -> String {
    match locale {
        Some(tag) => serde_json::json!([2, source, model, tag]),
        None => serde_json::json!([3, source, model]),
    }
    .to_string()
}

fn encode(settings: &PersistedSettings, marker: Option<&str>) -> StorageResult<String> {
    let mut value = serde_json::to_value(settings).map_err(|_| StorageError::Database)?;
    let fields = value.as_object_mut().ok_or(StorageError::Database)?;
    // Until the user accepts Scribe v3, the row keeps the ID a 0.5.2 build can open.
    if settings.moved_from_scribe_v2 {
        fields.insert("providerId".into(), retired::SCRIBE_V2.into());
        fields.remove("movedFromScribeV2");
    }
    if settings.microphone_input.is_none() {
        fields.remove("microphoneInput");
    }
    if !settings.recording_sounds {
        fields.remove("recordingSounds");
    }
    if settings.recording_sound_volume == super::models::default_sound_volume() {
        fields.remove("recordingSoundVolume");
    }
    if !settings.voice_isolation {
        fields.remove("voiceIsolation");
    }
    if !settings.scribe_keep_fillers {
        fields.remove("scribeKeepFillers");
    }
    if settings.scribe_mode == HostedMode::Regular {
        fields.remove("scribeMode");
    }
    if settings.deepgram_mode == HostedMode::Regular {
        fields.remove("deepgramMode");
    }
    if !settings.deepgram_share_audio {
        fields.remove("deepgramShareAudio");
    }
    if settings.language_mode != LanguageMode::Dynamic {
        fields.remove("languageMode");
    }
    if settings.favorite_languages.is_empty() {
        fields.remove("favoriteLanguages");
    }
    if settings.unlisted_language.is_none() {
        fields.remove("unlistedLanguage");
    }
    if marker.is_none() {
        fields.remove("transcriptionSource");
    }
    if matches!(marker, None | Some("1")) {
        fields.remove("localModel");
    }
    if settings.apple_speech_locale.is_none() {
        fields.remove("appleSpeechLocale");
    }
    if settings.hosted_fallback.is_none() {
        fields.remove("hostedFallback");
    }
    Ok(value.to_string())
}

pub fn ensure_default(connection: &Connection) -> StorageResult<()> {
    if marker(connection)?.is_some() {
        return read(connection).map(|_| ());
    }
    let mut settings = PersistedSettings::default();
    settings.validate()?;
    let value = encode(&settings, None)?;
    connection.execute(
        "INSERT OR IGNORE INTO settings(id,schema_version,revision,value_json,updated_at)
         VALUES(1,?1,0,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![SETTINGS_SCHEMA_VERSION, value],
    )?;
    Ok(())
}

impl EchoStorage {
    pub(crate) fn set_provider_key_saved(
        &self,
        account: &str,
        saved: bool,
    ) -> StorageResult<Option<SettingsUpdate>> {
        self.set_provider_key_saved_with(account, saved, |revision, patch| {
            self.update_settings(revision, patch)
        })
    }

    fn set_provider_key_saved_with(
        &self,
        account: &str,
        saved: bool,
        mut commit: impl FnMut(u64, SettingsPatch) -> StorageResult<SettingsUpdate>,
    ) -> StorageResult<Option<SettingsUpdate>> {
        loop {
            let current = self.read_settings()?;
            let markers = &current.settings.provider_key_saved;
            // An account without a marker has no saved key.
            if markers.get(account).copied().unwrap_or(false) == saved {
                return Ok(None);
            }
            match commit(
                current.revision,
                SettingsPatch {
                    provider_key_saved: Some([(account.into(), saved)].into_iter().collect()),
                    ..Default::default()
                },
            ) {
                Err(StorageError::RevisionConflict { .. }) => continue,
                result => return result.map(Some),
            }
        }
    }

    /// The settings the app uses. Groq's key metadata describes the selected item.
    pub fn read_settings(&self) -> StorageResult<SettingsEnvelope> {
        let (settings, ()) = self.read_settings_with(|_| ())?;
        Ok(settings)
    }

    /// The same settings, and what `note` answers about them before any other write can land.
    /// `note` must be short and must not re-enter storage.
    pub(crate) fn read_settings_with<T>(
        &self,
        note: impl FnOnce(&PersistedSettings) -> T,
    ) -> StorageResult<(SettingsEnvelope, T)> {
        let connection = self.lock()?;
        let current = super::credentials::project(&connection, read(&connection)?)?;
        let noted = note(&current.settings);
        Ok((current, noted))
    }

    /// Keep the validated revision stable through one short, nonblocking action.
    /// The action must not re-enter storage.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn with_settings_revision<T>(
        &self,
        expected_revision: u64,
        action: impl FnOnce() -> T,
    ) -> StorageResult<T> {
        let connection = self.lock()?;
        ensure_revision(expected_revision, read(&connection)?.revision)?;
        Ok(action())
    }

    pub fn update_settings(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
    ) -> StorageResult<SettingsUpdate> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let staged = stage(&transaction, expected_revision, patch)?;
        transaction.commit()?;
        Ok(self.finish(&connection, staged))
    }

    /// Commits a dashboard patch. A patch that changes launchAtLogin commits only after
    /// `set_login_item(new value)` succeeds, inside the same transaction and under the
    /// storage lock, so no other settings or credential write can land in between and a
    /// refused registration leaves the row and its revision unchanged. If the COMMIT
    /// itself fails, `set_login_item(previous value)` undoes the OS change; a failed undo
    /// is logged, and the dashboard's status check then reports the mismatch.
    pub fn update_settings_with_login_item<E>(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
        set_login_item: impl FnMut(bool) -> Result<(), E>,
    ) -> Result<SettingsUpdate, E>
    where
        E: From<StorageError> + std::fmt::Display,
    {
        self.update_settings_with_login_item_using(
            expected_revision,
            patch,
            set_login_item,
            |transaction| transaction.commit(),
        )
    }

    /// `commit` is the COMMIT step, replaceable so tests can make it fail.
    pub(super) fn update_settings_with_login_item_using<E>(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
        mut set_login_item: impl FnMut(bool) -> Result<(), E>,
        commit: impl FnOnce(Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<SettingsUpdate, E>
    where
        E: From<StorageError> + std::fmt::Display,
    {
        let mut connection = self.lock()?;
        let transaction = connection.transaction().map_err(StorageError::from)?;
        let staged = stage(&transaction, expected_revision, patch)?;
        let login_item_changed = staged
            .changed_fields
            .contains(&SettingsField::LaunchAtLogin);
        if login_item_changed {
            // Dropping the transaction on this error rolls the row back.
            set_login_item(staged.current.settings.launch_at_login)?;
        }
        if let Err(error) = commit(transaction) {
            if login_item_changed {
                if let Err(undo) = set_login_item(staged.previous.settings.launch_at_login) {
                    log::warn!(
                        "Login item could not be restored after a failed settings commit: {undo}"
                    );
                }
            }
            return Err(StorageError::from(error).into());
        }
        Ok(self.finish(&connection, staged))
    }

    pub(super) fn finish(&self, connection: &Connection, staged: StagedUpdate) -> SettingsUpdate {
        use std::sync::atomic::Ordering;
        if staged.changed_fields.iter().any(|field| {
            matches!(
                field,
                SettingsField::HistoryRetentionDays
                    | SettingsField::RecopyOnDoubleTap
                    | SettingsField::RestoreClipboard
                    | SettingsField::PushToTalkShortcut
                    | SettingsField::FallbackShortcut
            )
        }) {
            self.repeat_policy.fetch_add(1, Ordering::AcqRel);
            self.history_revision
                .store(staged.history_revision, Ordering::Release);
            self.repeat_enabled.store(
                staged.current.settings.recopy_on_double_tap,
                Ordering::Release,
            );
        }
        SettingsUpdate {
            cleanup_status: self.cleanup_deleted_pages(connection),
            previous: staged.previous,
            current: staged.current,
            changed_fields: staged.changed_fields,
        }
    }
}

/// A settings write made inside an open transaction, not yet committed.
pub(super) struct StagedUpdate {
    pub history_revision: u64,
    pub previous: SettingsEnvelope,
    pub current: SettingsEnvelope,
    pub changed_fields: Vec<SettingsField>,
}

pub(super) fn stage(
    transaction: &Transaction<'_>,
    expected_revision: u64,
    patch: SettingsPatch,
) -> StorageResult<StagedUpdate> {
    let previous = read(transaction)?;
    ensure_revision(expected_revision, previous.revision)?;
    let (next, changed_fields) = previous.settings.patched(patch)?;
    let current = write(transaction, previous.revision + 1, next)?;
    if changed_fields.contains(&SettingsField::HistoryRetentionDays) {
        super::retention::purge_with_current_time(
            transaction,
            current.settings.history_retention_days,
        )?;
    }
    Ok(StagedUpdate {
        history_revision: super::history::history_revision(transaction)?,
        previous: super::credentials::project(transaction, previous)?,
        current: super::credentials::project(transaction, current)?,
        changed_fields,
    })
}

/// The stored row as it is. Key metadata here is that of the speech accounts.
pub(super) fn read(connection: &Connection) -> StorageResult<SettingsEnvelope> {
    let (revision, value): (u64, String) = connection.query_row(
        "SELECT revision,value_json FROM settings WHERE id=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    // A Value alone silently keeps the last duplicate key. Check the raw
    // source first so conflicting destinations can never become Hosted.
    #[derive(serde::Deserialize)]
    struct SourceEvidence {
        #[serde(
            default,
            rename = "microphoneInput",
            deserialize_with = "super::models::explicit_value"
        )]
        _microphone_input: Option<String>,
        #[serde(default, rename = "voiceIsolation")]
        _voice_isolation: bool,
        #[serde(default, rename = "scribeKeepFillers")]
        _scribe_keep_fillers: bool,
        #[serde(
            default,
            rename = "scribeMode",
            deserialize_with = "super::models::explicit_value"
        )]
        _scribe_mode: Option<HostedMode>,
        #[serde(
            default,
            rename = "deepgramMode",
            deserialize_with = "super::models::explicit_value"
        )]
        _deepgram_mode: Option<HostedMode>,
        #[serde(default, rename = "deepgramShareAudio")]
        _deepgram_share_audio: bool,
        #[serde(default, rename = "recordingSounds")]
        _recording_sounds: bool,
        #[serde(default, rename = "recordingSoundVolume")]
        _recording_sound_volume: u8,
        #[serde(
            default,
            rename = "transcriptionSource",
            deserialize_with = "super::models::explicit_value"
        )]
        source: Option<TranscriptionSource>,
        #[serde(
            default,
            rename = "localModel",
            deserialize_with = "super::models::explicit_value"
        )]
        model: Option<LocalModel>,
        #[serde(
            default,
            rename = "appleSpeechLocale",
            deserialize_with = "super::models::explicit_value"
        )]
        locale: Option<String>,
        #[serde(
            default,
            rename = "hostedFallback",
            deserialize_with = "super::models::explicit_value"
        )]
        _hosted_fallback: Option<super::HostedFallback>,
        #[serde(
            default,
            rename = "languageMode",
            deserialize_with = "super::models::explicit_value"
        )]
        mode: Option<LanguageMode>,
        // Reject duplicate keys before conversion to Value.
        #[serde(rename = "favoriteLanguages")]
        _favorites: Option<Vec<String>>,
        #[serde(rename = "language")]
        _language: Option<String>,
        #[serde(rename = "unlistedLanguage")]
        _unlisted: Option<String>,
    }
    let raw: SourceEvidence = serde_json::from_str(&value).map_err(|_| StorageError::Database)?;
    match (
        marker(connection)?.as_deref(),
        raw.source,
        raw.model,
        raw.locale,
    ) {
        (None, None, None, None) | (Some("1"), Some(_), None, None) => (),
        (Some(saved), Some(source), Some(model), locale)
            if saved == evidence(source, model, locale.as_deref()) => {}
        _ => return Err(StorageError::Database),
    }
    let mut value: serde_json::Value =
        serde_json::from_str(&value).map_err(|_| StorageError::Database)?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("turboModeEnabled");
        fields.remove("providerEnvVarNames");
        if !fields.contains_key("providerKeySaved") {
            let saved: std::collections::BTreeMap<_, _> = ProviderId::accounts()
                .chain(retired::ACCOUNTS)
                .map(|id| {
                    let literal = fields
                        .get("providerCredentialModes")
                        .and_then(|modes| modes.get(id))
                        .and_then(serde_json::Value::as_str)
                        == Some("literal");
                    let recorded = fields
                        .get("providerKeyStatuses")
                        .and_then(|statuses| statuses.get(id))
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|status| matches!(status, "valid" | "unchecked" | "invalid"));
                    (id, literal && recorded)
                })
                .collect();
            fields.insert("providerKeySaved".into(), serde_json::json!(saved));
        }
        fields.remove("providerCredentialModes");
    }
    let mut settings: PersistedSettings =
        serde_json::from_value(value).map_err(|_| StorageError::Database)?;
    if settings.provider_id == retired::SCRIBE_V2 {
        settings.provider_id = ProviderId::ElevenLabsScribeV3.as_str().into();
        settings.moved_from_scribe_v2 = true;
    }
    if raw.mode.is_none() {
        settings.language = super::record_validation::validate_language(settings.language.take())?;
        if settings.language.is_some() {
            settings.language_mode = LanguageMode::Fixed;
        }
    }
    settings.validate()?;
    Ok(SettingsEnvelope { revision, settings })
}

pub(super) fn write(
    connection: &Connection,
    revision: u64,
    settings: PersistedSettings,
) -> StorageResult<SettingsEnvelope> {
    let previous = marker(connection)?;
    let next = if settings.apple_speech_locale.is_some()
        || settings.local_model == LocalModel::ParakeetQ8
        || !matches!(previous.as_deref(), None | Some("1"))
    {
        Some(evidence(
            settings.transcription_source,
            settings.local_model,
            settings.apple_speech_locale.as_deref(),
        ))
    } else if previous.is_some() || settings.transcription_source == TranscriptionSource::Local {
        Some("1".to_owned())
    } else {
        None
    };
    if let Some(saved) = next
        .as_deref()
        .filter(|saved| Some(*saved) != previous.as_deref())
    {
        connection.execute(
            "INSERT INTO schema_meta(key,value) VALUES('transcription_source',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [saved],
        )?;
    }
    let value = encode(&settings, next.as_deref())?;
    connection.execute(
        "UPDATE settings SET schema_version=?1,revision=?2,value_json=?3,
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=1",
        params![SETTINGS_SCHEMA_VERSION, revision, value],
    )?;
    Ok(SettingsEnvelope { revision, settings })
}

pub(super) fn ensure_revision(expected: u64, actual: u64) -> StorageResult<()> {
    if expected == actual {
        return Ok(());
    }
    Err(StorageError::RevisionConflict {
        resource: "settings",
        expected,
        actual,
    })
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    // Keep: a competing real settings write forces the production metadata retry path.
    #[test]
    fn credentials_marker_retries_revision_conflicts_and_preserves_other_settings() {
        let path = super::super::test_support::test_database("marker-conflict");
        let storage = super::super::test_support::initialized(&path);
        let account = ProviderId::GroqWhisperTurbo.account();
        let mut attempts = 0;
        let update = storage
            .set_provider_key_saved_with(account, true, |revision, patch| {
                attempts += 1;
                if attempts == 1 {
                    storage.update_settings(
                        revision,
                        SettingsPatch {
                            debug_logging_enabled: Some(true),
                            ..Default::default()
                        },
                    )?;
                }
                storage.update_settings(revision, patch)
            })
            .unwrap()
            .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(update.current.revision, 2);
        assert!(update.current.settings.debug_logging_enabled);
        assert!(update.current.settings.provider_key_saved[account]);
        assert_eq!(update.changed_fields, [SettingsField::ProviderKeySaved]);
        drop(storage);
        let reopened = super::super::test_support::initialized(&path);
        assert_eq!(reopened.read_settings().unwrap(), update.current);
        drop(reopened);
        super::super::test_support::cleanup(&path);
    }
}

#[cfg(test)]
#[test]
fn voice_isolation_old_rows_default_off_and_ambiguous_rows_fail_closed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("synthetic.sqlite3");
    let storage = super::test_support::initialized(&path);
    let settings = storage.read_settings().unwrap().settings;
    const SWITCHES: [&str; 3] = ["voiceIsolation", "scribeKeepFillers", "deepgramShareAudio"];
    let connection = storage.lock().unwrap();
    let original = encode(&settings, None).unwrap();
    for key in SWITCHES {
        assert_eq!(serde_json::to_value(&settings).unwrap()[key], false);
        assert!(!original.contains(key));
    }
    let load = |extra: &str| {
        let row = format!("{{{extra},{}", &original[1..]);
        connection
            .execute("UPDATE settings SET value_json=?1", [row])
            .unwrap();
        read(&connection)
    };
    for extra in [
        r#""microphoneInput":null"#,
        r#""microphoneInput":"device""#,
        r#""microphoneInput":"a","microphoneInput":"b""#,
        r#""recordingSounds":false,"recordingSounds":true"#,
        r#""recordingSoundVolume":20,"recordingSoundVolume":30"#,
        r#""recordingSounds":null"#,
        r#""recordingSoundVolume":null"#,
        r#""recordingSoundVolume":101"#,
    ] {
        assert!(load(extra).is_err(), "{extra}");
    }
    for key in SWITCHES {
        let on = format!(r#""{key}":true"#);
        let enabled = load(&on).unwrap().settings;
        let wire = serde_json::to_value(&enabled).unwrap();
        for other in SWITCHES {
            assert_eq!(wire[other], other == key, "{key} {other}");
        }
        assert!(encode(&enabled, None).unwrap().contains(&on));
        for extra in [
            format!(r#""{key}":null"#),
            format!(r#""{key}":1"#),
            format!(r#"{on},"{key}":false"#),
        ] {
            assert!(load(&extra).is_err(), "{extra}");
        }
    }
}
