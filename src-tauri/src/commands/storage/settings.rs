//! Initialized native settings reads and dashboard-only revision-checked updates.

use crate::providers::ProviderId;
use crate::services::local_models::{LocalModels, ModelId};
use crate::storage::{HostedMode, LocalModel, PersistedSettings, TranscriptionSource, PLATFORM};
use std::sync::Arc;
use tauri::{Emitter, Manager, WebviewWindow};

use crate::services::login_item;
use crate::storage::{
    EchoStorage, SettingsEnvelope, SettingsField, SettingsPatch, SettingsUpdate, StorageError,
};

use super::super::window_authorization::{require_dashboard, require_known_window};
use super::{events, synchronization};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    #[serde(flatten)]
    settings: SettingsEnvelope,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination_epoch: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DestinationConsent {
    revision: u64,
    from: TranscriptionSource,
    to: TranscriptionSource,
    provider_id: Option<String>,
    key_saved: Option<bool>,
    discard_retries: bool,
    from_local_model: LocalModel,
    to_local_model: Option<LocalModel>,
    from_apple_speech_locale: Option<String>,
    to_apple_speech_locale: Option<String>,
}

#[derive(PartialEq)]
enum Destination<'a> {
    Hosted(&'a str),
    Parakeet(ModelId),
    Apple(&'a str),
}

fn destination(settings: &PersistedSettings) -> Destination<'_> {
    if settings.transcription_source == TranscriptionSource::Hosted {
        Destination::Hosted(&settings.provider_id)
    } else if let Some(id) = settings.selected_parakeet() {
        Destination::Parakeet(id)
    } else {
        Destination::Apple(
            settings
                .apple_speech_locale
                .as_deref()
                .expect("validated Apple locale"),
        )
    }
}

/// The local model behind the saved fallback, whichever source is active.
fn fallback(settings: &PersistedSettings) -> Option<Destination<'_>> {
    let choice = settings.hosted_fallback.as_ref()?;
    Some(match choice.model.parakeet() {
        Some(id) => Destination::Parakeet(id),
        None => Destination::Apple(choice.locale.as_deref().expect("validated Apple locale")),
    })
}

/// The Parakeet model the next recording may need.
fn usable_parakeet(settings: &PersistedSettings) -> Option<ModelId> {
    match settings.transcription_source {
        TranscriptionSource::Local => settings.selected_parakeet(),
        TranscriptionSource::Hosted => settings.hosted_fallback.as_ref()?.model.parakeet(),
    }
}

fn validate_consent(
    current: &SettingsEnvelope,
    next: &PersistedSettings,
    consent: Option<&DestinationConsent>,
) -> Result<(), String> {
    let settings = &current.settings;
    let from = destination(settings);
    let to = destination(next);
    if settings.transcription_source == TranscriptionSource::Local && from != to {
        let provider = match to {
            Destination::Hosted(id) => Some(id),
            _ => None,
        };
        let key_saved = provider
            .map(|id| ProviderId::try_from(id).is_ok_and(|target| settings.key_saved(target)));
        if consent.is_some_and(|c| {
            c.revision == current.revision
                && c.from == settings.transcription_source
                && c.to == next.transcription_source
                && c.provider_id.as_deref() == provider
                && c.key_saved == key_saved
                && c.from_local_model == settings.local_model
                && c.to_local_model
                    == (next.transcription_source == TranscriptionSource::Local)
                        .then_some(next.local_model)
                && c.discard_retries
                && c.from_apple_speech_locale.as_deref()
                    == match from {
                        Destination::Apple(tag) => Some(tag),
                        _ => None,
                    }
                && c.to_apple_speech_locale.as_deref()
                    == match to {
                        Destination::Apple(tag) => Some(tag),
                        _ => None,
                    }
        }) {
            return Ok(());
        }
        return Err("destination_confirmation_required".into());
    }
    if consent.is_some() {
        return Err("destination_changed".into());
    }
    Ok(())
}

#[tauri::command]
pub fn get_persisted_settings(window: WebviewWindow) -> Result<SettingsSnapshot, String> {
    let settings = read_authorized_settings(
        require_known_window(&window),
        &window.state::<crate::storage::EchoStorage>(),
    )?;
    let destination_epoch =
        (window.label() == "overlay").then(|| window.state::<Arc<LocalModels>>().engine.epoch());
    Ok(SettingsSnapshot {
        settings,
        destination_epoch,
    })
}

fn read_authorized_settings(
    authorization: Result<(), String>,
    storage: &crate::storage::EchoStorage,
) -> Result<SettingsEnvelope, String> {
    authorization?;
    storage.read_settings().map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn update_persisted_settings(
    expected_revision: u64,
    patch: SettingsPatch,
    consent: Option<DestinationConsent>,
    window: WebviewWindow,
) -> Result<SettingsUpdate, String> {
    update_settings_with(
        expected_revision,
        patch,
        consent,
        window,
        crate::services::local_engine::available,
        |window, update| {
            let synchronization = synchronization::apply_settings(window, &update.current);
            events::emit_settings(window, update);
            let retention_event = emit_retention_change(window, update);
            synchronization?;
            retention_event
        },
    )
    .await
}

pub(crate) async fn update_settings_with<R: tauri::Runtime>(
    expected_revision: u64,
    patch: SettingsPatch,
    consent: Option<DestinationConsent>,
    window: WebviewWindow<R>,
    helper_available: fn() -> bool,
    publish: impl FnOnce(&WebviewWindow<R>, &SettingsUpdate) -> Result<(), String> + Send + 'static,
) -> Result<SettingsUpdate, String> {
    update_settings_on(
        PLATFORM,
        expected_revision,
        patch,
        consent,
        window,
        helper_available,
        publish,
    )
    .await
}

/// `os` is the platform whose limits apply.
async fn update_settings_on<R: tauri::Runtime>(
    os: &str,
    expected_revision: u64,
    patch: SettingsPatch,
    consent: Option<DestinationConsent>,
    window: WebviewWindow<R>,
    helper_available: fn() -> bool,
    publish: impl FnOnce(&WebviewWindow<R>, &SettingsUpdate) -> Result<(), String> + Send + 'static,
) -> Result<SettingsUpdate, String> {
    require_dashboard(&window)?;
    if patch.scribe_mode == Some(HostedMode::Live) && !HostedMode::live_runs_on(os) {
        return Err("scribe_live_unavailable".into());
    }
    if patch.deepgram_mode == Some(HostedMode::Live) && !HostedMode::live_runs_on(os) {
        return Err("deepgram_live_unavailable".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let app = window.app_handle();
        let models = app.state::<std::sync::Arc<crate::services::local_models::LocalModels>>();
        let transition = (patch.transcription_source.is_some()
            || patch.provider_id.is_some()
            || patch.local_model.is_some()
            || patch.apple_speech_locale.is_some()
            || patch.scribe_mode.is_some()
            || patch.deepgram_mode.is_some()
            || !patch.hosted_fallback.is_missing())
        .then(|| models.engine.transition())
        .transpose()?;
        let mut verified = Vec::new();
        if transition.is_some() || consent.is_some() {
            let current = app
                .state::<EchoStorage>()
                .read_settings()
                .map_err(|e| e.to_string())?;
            if current.revision != expected_revision {
                return Err(StorageError::RevisionConflict {
                    resource: "settings",
                    expected: expected_revision,
                    actual: current.revision,
                }
                .to_string());
            }
            let patched = current.settings.patched(patch.clone());
            let (next, _) = patched.map_err(|e| e.to_string())?;
            validate_consent(&current, &next, consent.as_ref())?;
            // Only a new choice must be installed. A saved one stays when its files are gone.
            let selected =
                Some(destination(&next)).filter(|to| *to != destination(&current.settings));
            let replaced = fallback(&next)
                .filter(|_| next.hosted_fallback != current.settings.hosted_fallback);
            for choice in selected.into_iter().chain(replaced) {
                match choice {
                    Destination::Hosted(_) => (),
                    Destination::Parakeet(id) => {
                        if !helper_available() {
                            return Err("local_unavailable".into());
                        }
                        verified.push(
                            models
                                .reserve(id)
                                .verify(|| true)
                                .map_err(|_| "local_unavailable")?,
                        );
                    }
                    Destination::Apple(locale) => {
                        if !app
                            .try_state::<crate::services::apple_speech::AppleSpeech>()
                            .is_some_and(|speech| speech.installed(locale))
                        {
                            return Err("apple_speech_unavailable".into());
                        }
                    }
                }
            }
        }
        for model in &verified {
            model.check().map_err(|_| "local_unavailable")?;
        }
        commit_settings(
            &window.state::<EchoStorage>(),
            expected_revision,
            patch,
            crate::platform::voice_isolation_available,
            |id| matches!(crate::audio::inputs::preferred_device(id), Ok(Some(_))),
            |on| login_item::set_registered(app, on),
            |update| {
                let mut unloaded = Ok(());
                let (previous, current) = (&update.previous.settings, &update.current.settings);
                let moved = destination(previous) != destination(current);
                if moved
                    || previous.scribe_mode != current.scribe_mode
                    || previous.deepgram_mode != current.deepgram_mode
                    || previous.hosted_fallback != current.hosted_fallback
                {
                    let epoch = transition
                        .as_ref()
                        .expect("destination transition")
                        .advance();
                    if let Some(entries) =
                        app.try_state::<crate::commands::stt::segments::CaptureDictations>()
                    {
                        entries.revoke_recoveries();
                    }
                    let _ = app.emit_to("overlay", "echo-destination-epoch", epoch);
                    // A worker holds one model, so one that no recording can use must go first.
                    let resident = models.engine.status().model_id;
                    if (moved && previous.selected_parakeet().is_some())
                        || (resident.is_some() && resident != usable_parakeet(current))
                    {
                        unloaded = models.engine.unload(None).map_err(str::to_owned);
                    }
                }
                drop(transition);
                publish(&window, update)?;
                unloaded
            },
        )
    })
    .await
    .map_err(|_| "settings_worker_failed")?
}

/// The renderer matches this prefix to show the Background card's login-item alert.
const LOGIN_ITEM_FAILED: &str = "login_item_failed";

/// Commits the patch, then hands the committed update to `publish` (runtime, tray and
/// settings event). A launchAtLogin change commits only if `set_login_item` succeeds,
/// and is otherwise refused with `login_item_failed: <detail>`, no change and nothing
/// published. `publish` runs after the storage lock is released because it reads storage.
fn commit_settings(
    storage: &EchoStorage,
    expected_revision: u64,
    patch: SettingsPatch,
    isolation_available: fn() -> bool,
    input_available: impl FnOnce(&str) -> bool,
    mut set_login_item: impl FnMut(bool) -> Result<(), String>,
    publish: impl FnOnce(&SettingsUpdate) -> Result<(), String>,
) -> Result<SettingsUpdate, String> {
    if let crate::storage::PatchValue::Value(Some(id)) = &patch.microphone_input {
        // Enumerate outside the storage lock. The commit checks the revision again.
        let current = storage.read_settings().map_err(|error| error.to_string())?;
        if current.revision != expected_revision {
            return Err(StorageError::RevisionConflict {
                resource: "settings",
                expected: expected_revision,
                actual: current.revision,
            }
            .to_string());
        }
        if current.settings.microphone_input.as_ref() != Some(id) {
            let patched = current.settings.patched(patch.clone());
            patched.map_err(|error| error.to_string())?;
            if !input_available(id) {
                return Err("microphone_input_unavailable".into());
            }
        }
    }
    if patch.voice_isolation == Some(true) && !isolation_available() {
        return Err("voice_isolation_unavailable".into());
    }
    let update = storage
        .update_settings_with_login_item(expected_revision, patch, |on| {
            set_login_item(on)
                .map_err(|detail| SaveRefusal(format!("{LOGIN_ITEM_FAILED}: {detail}")))
        })
        .map_err(|SaveRefusal(message)| message)?;
    publish(&update)?;
    Ok(update)
}

/// A refused save as the renderer receives it.
struct SaveRefusal(String);

impl From<StorageError> for SaveRefusal {
    fn from(error: StorageError) -> Self {
        Self(error.to_string())
    }
}

impl std::fmt::Display for SaveRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn emit_retention_change(window: &WebviewWindow, update: &SettingsUpdate) -> Result<(), String> {
    if !update
        .changed_fields
        .contains(&SettingsField::HistoryRetentionDays)
    {
        return Ok(());
    }
    let preview = window
        .state::<crate::storage::EchoStorage>()
        .preview_retention(update.current.settings.history_retention_days)
        .map_err(|error| error.to_string())?;
    events::emit_history_revision(window, preview.history_revision, "purge", None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::PersistedSettings;

    #[test]
    fn microphone_input_revalidates_only_new_choices_and_reset_removes_the_key() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.sqlite3");
        let storage = crate::storage::test_support::initialized(&path);
        let id = "a".repeat(64);
        let save = |storage: &EchoStorage, revision, patch, available: Option<bool>| {
            commit_settings(
                storage,
                revision,
                serde_json::from_value(patch).unwrap(),
                || panic!("isolation probe"),
                |key| {
                    assert_eq!(key, id);
                    available.expect("unexpected enumeration")
                },
                |_| panic!("login change"),
                |_| Ok(()),
            )
        };
        assert_eq!(
            storage.read_settings().unwrap().settings.microphone_input,
            None
        );
        for invalid in ["".into(), "a".repeat(63), "A".repeat(64), format!(" {id}")] {
            assert!(save(
                &storage,
                0,
                serde_json::json!({"microphoneInput":invalid}),
                None
            )
            .is_err());
        }
        let selection = serde_json::json!({"microphoneInput":id});
        assert_eq!(
            save(&storage, 0, selection.clone(), Some(false)).unwrap_err(),
            "microphone_input_unavailable"
        );
        let update = save(&storage, 0, selection.clone(), Some(true)).unwrap();
        assert_eq!(update.changed_fields, [SettingsField::MicrophoneInput]);
        assert!(save(
            &storage,
            0,
            serde_json::json!({"microphoneInput":"b".repeat(64)}),
            None
        )
        .unwrap_err()
        .contains("revision conflict"));
        drop(storage);
        let storage = crate::storage::test_support::initialized(&path);
        assert_eq!(storage.read_settings().unwrap(), update.current);
        let unrelated = save(
            &storage,
            1,
            serde_json::json!({"debugLoggingEnabled":true}),
            None,
        )
        .unwrap();
        assert_eq!(
            unrelated.current.settings.microphone_input.as_ref(),
            Some(&id)
        );
        let same = save(&storage, unrelated.current.revision, selection, None).unwrap();
        assert!(same.changed_fields.is_empty());
        let reset = save(
            &storage,
            same.current.revision,
            serde_json::json!({"microphoneInput":null}),
            None,
        )
        .unwrap();
        assert_eq!(reset.changed_fields, [SettingsField::MicrophoneInput]);
        assert_eq!(reset.current.settings.microphone_input, None);
        let row: String = rusqlite::Connection::open(path)
            .unwrap()
            .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap();
        assert!(!row.contains("microphoneInput"));
    }

    #[test]
    fn recording_sounds_persist_only_nondefaults_and_reject_invalid_changes() {
        const MODEL_SWITCHES: [&str; 2] = ["scribeKeepFillers", "deepgramShareAudio"];
        for key in MODEL_SWITCHES {
            for invalid in [
                format!(r#"{{"{key}":null}}"#),
                format!(r#"{{"{key}":1}}"#),
                format!(r#"{{"{key}":"true"}}"#),
                format!(r#"{{"{key}":true,"{key}":false}}"#),
            ] {
                assert!(
                    serde_json::from_str::<SettingsPatch>(&invalid).is_err(),
                    "{invalid}"
                );
            }
        }
        for invalid in [
            r#"{"recordingSounds":null}"#,
            r#"{"recordingSounds":1}"#,
            r#"{"recordingSounds":true,"recordingSounds":false}"#,
            r#"{"recordingSoundVolume":null}"#,
            r#"{"recordingSoundVolume":"20"}"#,
            r#"{"recordingSoundVolume":0.5}"#,
            r#"{"recordingSoundVolume":-1}"#,
            r#"{"recordingSoundVolume":0,"recordingSoundVolume":50}"#,
        ] {
            assert!(serde_json::from_str::<SettingsPatch>(invalid).is_err());
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.sqlite3");
        let storage = crate::storage::test_support::initialized(&path);
        let original = storage.read_settings().unwrap();
        let wire = serde_json::to_value(&original.settings).unwrap();
        assert_eq!(wire["recordingSounds"], false);
        assert_eq!(wire["recordingSoundVolume"], 50);
        let row = || {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row("SELECT value_json FROM settings WHERE id=1", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
        };
        let legacy = row();
        assert!(!legacy.contains("recordingSound"));
        let save = |storage: &EchoStorage, revision, patch| {
            commit_settings(
                storage,
                revision,
                serde_json::from_value(patch).unwrap(),
                || panic!("isolation probe"),
                |_| panic!("input probe"),
                |_| panic!("login change"),
                |_| Ok(()),
            )
        };
        assert!(save(
            &storage,
            0,
            serde_json::json!({"recordingSounds":true, "recordingSoundVolume":101})
        )
        .is_err());
        assert_eq!(storage.read_settings().unwrap(), original);
        let update = save(
            &storage,
            0,
            serde_json::json!({"recordingSounds":true, "recordingSoundVolume":100}),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap()["changedFields"],
            serde_json::json!(["recordingSounds", "recordingSoundVolume"])
        );
        drop(storage);
        let storage = crate::storage::test_support::initialized(&path);
        assert_eq!(storage.read_settings().unwrap(), update.current);
        assert!(save(&storage, 0, serde_json::json!({"recordingSoundVolume":0})).is_err());
        let disabled = save(&storage, 1, serde_json::json!({"recordingSounds":false})).unwrap();
        assert_eq!(disabled.current.settings.recording_sound_volume, 100);
        assert!(!row().contains("recordingSounds"));
        let reset = save(&storage, 2, serde_json::json!({"recordingSoundVolume":50})).unwrap();
        assert_eq!(reset.current.settings, original.settings);
        assert_eq!(row(), legacy);

        // Each model switch stores its own key alone while it is on, and nothing while off.
        let mut storage = storage;
        let mut revision = reset.current.revision;
        for key in MODEL_SWITCHES {
            let on = save(&storage, revision, serde_json::json!({key:true})).unwrap();
            assert_eq!(
                serde_json::to_value(&on).unwrap()["changedFields"],
                serde_json::json!([key])
            );
            let mut expected: serde_json::Value = serde_json::from_str(&legacy).unwrap();
            expected[key] = true.into();
            assert_eq!(row(), expected.to_string());
            drop(storage);
            storage = crate::storage::test_support::initialized(&path);
            assert_eq!(storage.read_settings().unwrap(), on.current);
            assert!(save(&storage, revision, serde_json::json!({key:false})).is_err());
            assert_eq!(storage.read_settings().unwrap(), on.current);
            let off = save(&storage, revision + 1, serde_json::json!({key:false})).unwrap();
            assert_eq!(off.current.settings, original.settings);
            assert_eq!(row(), legacy);
            revision = off.current.revision;
        }
    }

    #[test]
    fn voice_isolation_writes_survive_restart_and_allow_disabling_without_support() {
        for invalid in [
            r#"{"voiceIsolation":null}"#,
            r#"{"voiceIsolation":"true"}"#,
            r#"{"voiceIsolation":false,"voiceIsolation":true}"#,
        ] {
            assert!(serde_json::from_str::<SettingsPatch>(invalid).is_err());
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.sqlite3");
        let storage = crate::storage::test_support::initialized(&path);
        let original = storage.read_settings().unwrap();
        let save = |storage: &EchoStorage, revision, enabled: bool, available: fn() -> bool| {
            let patch =
                serde_json::from_value(serde_json::json!({"voiceIsolation":enabled})).unwrap();
            commit_settings(
                storage,
                revision,
                patch,
                available,
                |_| panic!("input probe"),
                |_| panic!("login change"),
                |_| Ok(()),
            )
        };
        assert_eq!(
            save(&storage, 0, true, || false).unwrap_err(),
            "voice_isolation_unavailable"
        );
        assert_eq!(storage.read_settings().unwrap(), original);
        let update = save(&storage, 0, true, || true).unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap()["changedFields"],
            serde_json::json!(["voiceIsolation"])
        );
        assert!(update.current.settings.voice_isolation);
        assert_eq!(update.current.revision, 1);
        assert!(save(&storage, 0, false, || false)
            .unwrap_err()
            .contains("revision conflict"));
        drop(storage);
        let storage = crate::storage::test_support::initialized(&path);
        assert_eq!(storage.read_settings().unwrap(), update.current);
        let disabled = save(&storage, 1, false, || panic!("disable must not probe")).unwrap();
        assert_eq!(disabled.current.settings, original.settings);
        let json: String = rusqlite::Connection::open(path)
            .unwrap()
            .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap();
        assert!(!json.contains("voiceIsolation"));
    }

    #[test]
    fn local_selection_requires_dashboard_helper_verified_file_and_current_revision() {
        use crate::services::{local_engine, local_models::LocalModels};
        use crate::storage::TranscriptionSource;
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.sqlite3");
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let models = LocalModels::fixture(root.path().into(), None, root.path().join("unused"));
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let models = Arc::new(LocalModels::new(root.path().into()));
        let app = tauri::test::mock_builder()
            .manage(crate::storage::test_support::initialized(&path))
            .manage(models)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap()
        };
        let dashboard = window("dashboard");
        let overlay = window("overlay");
        let storage = app.state::<EchoStorage>();
        let db = rusqlite::Connection::open(&path).unwrap();
        let marker = || {
            db.query_row(
                "SELECT count(*) FROM schema_meta WHERE key='transcription_source'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        let published = Arc::new(Mutex::new(Vec::new()));
        let before = storage.read_settings().unwrap();
        let select = |window: &WebviewWindow<tauri::test::MockRuntime>,
                      revision,
                      available: fn() -> bool| {
            let updates = published.clone();
            tauri::async_runtime::block_on(update_settings_with(
                revision,
                SettingsPatch {
                    transcription_source: Some(TranscriptionSource::Local),
                    ..Default::default()
                },
                None,
                window.clone(),
                available,
                move |_, update| {
                    updates.lock().unwrap().push(update.current.clone());
                    Ok(())
                },
            ))
        };
        let refused = |result: Result<SettingsUpdate, String>, expected: &str| {
            assert_eq!(result.unwrap_err(), expected);
            assert_eq!(storage.read_settings().unwrap(), before);
            assert_eq!(marker(), 0);
            assert!(published.lock().unwrap().is_empty());
        };
        refused(
            tauri::async_runtime::block_on(update_settings_with(
                0,
                SettingsPatch {
                    recording_sounds: Some(true),
                    recording_sound_volume: Some(0),
                    deepgram_share_audio: Some(true),
                    ..Default::default()
                },
                None,
                overlay.clone(),
                || panic!("helper probe"),
                |_, _| panic!("unauthorized publish"),
            )),
            "window_not_authorized",
        );
        refused(
            select(&overlay, 0, || panic!("unauthorized helper probe")),
            "window_not_authorized",
        );
        assert!(!local_engine::available());
        refused(
            select(&dashboard, 0, local_engine::available),
            "local_unavailable",
        );

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let installed = root.path().join("models/small.gguf");
            // A valid file populates the digest cache even when the revision loses.
            refused(
                select(&dashboard, 1, || true),
                "settings revision conflict: expected 1, actual 0",
            );
            std::fs::write(&installed, b"bad").unwrap();
            refused(select(&dashboard, 0, || true), "local_unavailable");
            std::fs::rename(&installed, root.path().join("invalid")).unwrap();
            refused(select(&dashboard, 0, || true), "local_unavailable");
            std::fs::write(&installed, b"abc").unwrap();
            db.execute_batch("CREATE TRIGGER refuse_source BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
            refused(
                select(&dashboard, 0, || true),
                "storage database operation failed",
            );
            db.execute_batch("DROP TRIGGER refuse_source").unwrap();
            let saved = select(&dashboard, 0, || true).unwrap().current;
            assert_eq!(saved.revision, 1);
            assert_eq!(
                saved.settings.transcription_source,
                TranscriptionSource::Local
            );
            assert_eq!(storage.read_settings().unwrap(), saved);
            assert_eq!(marker(), 1);
            assert_eq!(*published.lock().unwrap(), vec![saved.clone()]);

            // The installed Q4 cannot satisfy a Q8 selection, even with a warm digest cache.
            let patch = SettingsPatch {
                local_model: Some(LocalModel::ParakeetQ8),
                ..Default::default()
            };
            let consent = serde_json::json!({
                "revision": 1, "from": "local", "to": "local", "discardRetries": true,
                "fromLocalModel": ModelId::Q4, "toLocalModel": ModelId::Q8
            });
            let mut missing = consent.clone();
            missing.as_object_mut().unwrap().remove("fromLocalModel");
            assert!(serde_json::from_value::<DestinationConsent>(missing).is_err());
            let models = app.state::<Arc<LocalModels>>();
            let q8 = root.path().join("models/small-q8.gguf");
            std::fs::rename(&q8, root.path().join("absent-q8")).unwrap();
            for bytes in [None, Some(b"bad!")] {
                if let Some(bytes) = bytes {
                    std::fs::write(&q8, bytes).unwrap();
                }
                let result = tauri::async_runtime::block_on(update_settings_with(
                    1,
                    patch.clone(),
                    Some(serde_json::from_value(consent.clone()).unwrap()),
                    dashboard.clone(),
                    || true,
                    |_, _| panic!("published unverified model"),
                ));
                assert_eq!(result.unwrap_err(), "local_unavailable");
                assert_eq!(models.engine.epoch(), 1);
                assert_eq!(storage.read_settings().unwrap(), saved);
            }
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    mod hosted_fallback {
        use super::*;
        use crate::services::apple_speech::AppleSpeech;
        use crate::storage::{APPLE_MODEL, LOCAL_MODEL, LOCAL_MODEL_Q8};
        use serde_json::{json, Value};
        use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Mutex};
        use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};

        type App = tauri::App<MockRuntime>;

        fn executable(path: &Path, source: &[u8]) {
            fs::write(path, source).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }

        /// Both Parakeet files and Apple Speech in en-US and en-GB, all synthetic.
        fn app(root: &Path) -> App {
            let apple = root.canonicalize().unwrap().join("echo-apple-speech");
            executable(
                &apple,
                include_bytes!("../stt/segments_tests/apple_fixture.py"),
            );
            fs::write(root.join("mode"), "ok").unwrap();
            mock_builder()
                .manage(crate::storage::test_support::initialized(
                    &root.join("settings.sqlite3"),
                ))
                .manage(LocalModels::fixture(
                    root.into(),
                    None,
                    root.join("local-engine"),
                ))
                .manage(AppleSpeech::fixture(apple, true))
                .build(mock_context(noop_assets()))
                .unwrap()
        }

        fn window(app: &App, label: &str) -> WebviewWindow<MockRuntime> {
            app.get_webview_window(label).unwrap_or_else(|| {
                tauri::WebviewWindowBuilder::new(app, label, Default::default())
                    .build()
                    .unwrap()
            })
        }

        fn save(
            app: &App,
            patch: Value,
            consent: Value,
            available: fn() -> bool,
        ) -> Result<SettingsUpdate, String> {
            let revision = app.state::<EchoStorage>().read_settings().unwrap().revision;
            tauri::async_runtime::block_on(update_settings_with(
                revision,
                serde_json::from_value(patch).unwrap(),
                serde_json::from_value(consent).unwrap(),
                window(app, "dashboard"),
                available,
                |_, _| Ok(()),
            ))
        }

        fn chosen(app: &App) -> Value {
            let settings = app.state::<EchoStorage>().read_settings().unwrap().settings;
            serde_json::to_value(settings).unwrap()["hostedFallback"].clone()
        }

        // Keep: a new choice must be installed, and a refusal for any reason changes nothing. Once
        // saved the choice outlives its files, and neither keeping nor clearing it checks them.
        #[test]
        fn a_new_choice_is_checked_and_a_saved_one_outlives_its_files() {
            use crate::commands::local_models::{
                get_local_model_status, remove_local_model, Confirmation, FileArgs, Target,
            };
            let root = tempfile::tempdir().unwrap();
            let app = app(root.path());
            let storage = app.state::<EchoStorage>();
            let models = app.state::<Arc<LocalModels>>();
            let engine = &models.engine;
            let probed: fn() -> bool = || panic!("probed the engine");
            let q8 = json!({"hostedFallback": {"model": LOCAL_MODEL_Q8}});
            let apple =
                |tag: &str| json!({"hostedFallback": {"model": APPLE_MODEL, "locale": tag}});
            save(&app, apple("en-GB"), json!(null), probed).unwrap();
            assert_eq!(engine.epoch(), 1);
            let before = storage.read_settings().unwrap();

            let published = Arc::new(Mutex::new(0));
            let refused = |label: &str,
                           revision: u64,
                           patch: &Value,
                           consent: Value,
                           available: fn() -> bool,
                           expected: &str| {
                let count = published.clone();
                let result = tauri::async_runtime::block_on(update_settings_with(
                    revision,
                    serde_json::from_value(patch.clone()).unwrap(),
                    serde_json::from_value(consent).unwrap(),
                    window(&app, label),
                    available,
                    move |_, _| {
                        *count.lock().unwrap() += 1;
                        Ok(())
                    },
                ));
                assert_eq!(result.unwrap_err(), expected, "{patch}");
                assert_eq!(storage.read_settings().unwrap(), before, "{patch}");
                assert_eq!(engine.epoch(), 1, "{patch}");
                assert_eq!(*published.lock().unwrap(), 0, "{patch}");
            };
            let none = || json!(null);
            let clear = json!({"hostedFallback": null});
            for patch in [&q8, &clear] {
                refused("overlay", 1, patch, none(), probed, "window_not_authorized");
                let stale = "settings revision conflict: expected 0, actual 1";
                refused("dashboard", 0, patch, none(), probed, stale);
                let held = engine.admit(None).unwrap();
                refused("dashboard", 1, patch, none(), probed, "dictation_busy");
                drop(held);
            }
            let unusable = json!({"hostedFallback": {"model": APPLE_MODEL}});
            let invalid = "invalid storage field: hostedFallback";
            refused("dashboard", 1, &unusable, none(), probed, invalid);
            let uninstalled = "apple_speech_unavailable";
            refused("dashboard", 1, &apple("fr-CA"), none(), probed, uninstalled);
            refused("dashboard", 1, &q8, none(), || false, "local_unavailable");
            let file = root.path().join("models/small-q8.gguf");
            fs::write(&file, b"bad!").unwrap();
            refused("dashboard", 1, &q8, none(), || true, "local_unavailable");
            fs::remove_file(&file).unwrap();
            refused("dashboard", 1, &q8, none(), || true, "local_unavailable");
            fs::write(&file, b"wxyz").unwrap();
            // The Hosted destination stays the same, so there is nothing to consent to.
            let consent = json!({"revision": 1, "from": "hosted", "to": "hosted",
                "providerId": "groq-whisper-turbo", "discardRetries": true,
                "fromLocalModel": LOCAL_MODEL});
            refused("dashboard", 1, &q8, consent, probed, "destination_changed");
            let db = rusqlite::Connection::open(root.path().join("settings.sqlite3")).unwrap();
            db.execute_batch("CREATE TRIGGER refuse BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
            let failed = "storage database operation failed";
            refused("dashboard", 1, &q8, none(), || true, failed);
            db.execute_batch("DROP TRIGGER refuse").unwrap();

            // A saved choice fences what the last destination left behind.
            let update = save(&app, q8.clone(), json!(null), || true).unwrap();
            assert_eq!(
                serde_json::to_value(&update.changed_fields).unwrap(),
                json!(["hostedFallback"])
            );
            assert_eq!(chosen(&app), q8["hostedFallback"]);
            assert_eq!(engine.epoch(), 2);
            assert!(engine.admit(Some(1)).is_err());

            let target = || {
                FileArgs(Target {
                    model_id: ModelId::Q8,
                })
            };
            let dashboard = || window(&app, "dashboard");
            tauri::async_runtime::block_on(async {
                let status = get_local_model_status(dashboard(), target()).await.unwrap();
                let status = serde_json::to_value(status).unwrap();
                let confirmed = Confirmation {
                    model_id: ModelId::Q8,
                    generation: status["status"]["generation"].as_str().unwrap().into(),
                };
                remove_local_model(dashboard(), FileArgs(confirmed))
                    .await
                    .unwrap();
            });
            assert!(!file.exists());
            for (patch, epoch) in [
                (json!({"debugLoggingEnabled": true}), 2),
                (q8.clone(), 2),
                (json!({"providerId": "deepgram-nova-3"}), 3),
            ] {
                save(&app, patch.clone(), json!(null), probed).unwrap();
                assert_eq!(chosen(&app), q8["hostedFallback"], "{patch}");
                assert_eq!(engine.epoch(), epoch, "{patch}");
            }
            save(&app, clear, json!(null), probed).unwrap();
            assert_eq!(chosen(&app), json!(null));
            assert_eq!(engine.epoch(), 4);
        }

        // Keep: a warm model that no recording can use any more must be gone before the next one
        // needs the engine, and a change to the fallback never unloads the active Local model.
        #[test]
        fn a_change_unloads_only_a_warm_model_that_no_choice_uses() {
            use crate::services::local_engine::Engine;
            const Q4: ModelId = ModelId::Q4;
            let fallback = |model: &str| json!({"hostedFallback": {"model": model}});
            for (setup, change, kept) in [
                (json!({}), json!({"hostedFallback": null}), false),
                (json!({}), fallback(LOCAL_MODEL_Q8), false),
                (
                    json!({}),
                    json!({"transcriptionSource": "local", "localModel": LOCAL_MODEL_Q8}),
                    false,
                ),
                (json!({}), json!({"providerId": "deepgram-nova-3"}), true),
                (
                    json!({"transcriptionSource": "local"}),
                    fallback(LOCAL_MODEL_Q8),
                    true,
                ),
            ] {
                let root = tempfile::tempdir().unwrap();
                let app = app(root.path());
                // Answers OPEN once, then every RESET, in the engine's framing.
                executable(
                    &root.path().join("local-engine"),
                    br#"#!/bin/sh
frame() {
    set -- $(/bin/dd bs=1 count=12 2>/dev/null | /usr/bin/od -An -tu4)
    [ "$#" -eq 3 ] || exit 0
    [ "$3" = 0 ] || /usr/bin/head -c "$3" >/dev/null
}
frame
printf 'EIPC\002\000\001\200\000\000\000\000'
while frame; do printf 'EIPC\002\000\004\200\000\000\000\000'; done
"#,
                );
                save(&app, fallback(LOCAL_MODEL), json!(null), || true).unwrap();
                save(&app, setup, json!(null), || true).unwrap();
                let models = app.state::<Arc<LocalModels>>().inner().clone();
                let warm = Engine::start(models.reserve(Q4));
                tauri::async_runtime::block_on(warm.finish()).unwrap();
                assert_eq!(models.engine.status().model_id, Some(Q4));
                save(&app, change.clone(), json!(null), || true).unwrap();
                let status = models.engine.status();
                assert_eq!(status.model_id, kept.then_some(Q4), "{change}");
                assert_eq!(
                    status.state,
                    if kept { "idle" } else { "stopped" },
                    "{change}"
                );
                models.shutdown();
            }
        }
    }

    // Keep: Local can still name a removed Hosted model. Switching to it must fail before Echo
    // unloads the Local model or drops a pending retry, whatever the renderer consents to.
    #[test]
    fn local_cannot_switch_to_a_removed_hosted_model() {
        use crate::services::local_models::LocalModels;
        use std::sync::Arc;
        for id in crate::providers::retired::ACCOUNTS {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("settings.sqlite3");
            let app = tauri::test::mock_builder()
                .manage(crate::storage::test_support::initialized(&path))
                .manage(Arc::new(LocalModels::new(root.path().into())))
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(&format!(
                    "UPDATE settings SET value_json=json_set(value_json,'$.providerId','{id}','$.transcriptionSource','local');
                     INSERT INTO schema_meta VALUES('transcription_source','1');"
                ))
                .unwrap();
            let dashboard = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
                .build()
                .unwrap();
            let storage = app.state::<EchoStorage>();
            let before = storage.read_settings().unwrap();
            assert_eq!(before.settings.provider_id, id);
            for provider_id in [None, Some(id.to_owned())] {
                let consent = serde_json::json!({
                    "revision": before.revision, "from": "local", "to": "hosted",
                    "providerId": id, "keySaved": false, "discardRetries": true,
                    "fromLocalModel": ModelId::Q4,
                });
                let refused = tauri::async_runtime::block_on(update_settings_with(
                    before.revision,
                    SettingsPatch {
                        transcription_source: Some(TranscriptionSource::Hosted),
                        provider_id,
                        ..Default::default()
                    },
                    Some(serde_json::from_value(consent).unwrap()),
                    dashboard.clone(),
                    || panic!("helper probe"),
                    |_, _| panic!("published a removed model"),
                ));
                assert_eq!(refused.unwrap_err(), "invalid storage field: providerId");
                assert_eq!(app.state::<Arc<LocalModels>>().engine.epoch(), 0);
                assert_eq!(storage.read_settings().unwrap(), before);
            }
        }
    }

    // Keep: leaving Local sends audio to a paid provider. Consent names the exact model, and
    // Scribe v3 reports the key saved under the Scribe v2 account.
    #[test]
    fn leaving_local_requires_consent_for_the_exact_model_and_its_shared_key() {
        const TARGETS: [(&str, &str); 2] = [
            ("elevenlabs-scribe-v3", "elevenlabs-scribe-v2"),
            (
                "openai-gpt-4o-mini-transcribe",
                "openai-gpt-4o-mini-transcribe",
            ),
        ];
        let envelope = |account: &str, saved: Option<bool>| {
            let mut settings = PersistedSettings {
                transcription_source: TranscriptionSource::Local,
                ..Default::default()
            };
            settings.provider_key_saved.remove(account);
            if let Some(saved) = saved {
                settings.provider_key_saved.insert(account.into(), saved);
            }
            SettingsEnvelope {
                revision: 4,
                settings,
            }
        };
        for (target, account) in TARGETS {
            for saved in [None, Some(false), Some(true)] {
                let current = envelope(account, saved);
                let next = PersistedSettings {
                    transcription_source: TranscriptionSource::Hosted,
                    provider_id: target.into(),
                    ..current.settings.clone()
                };
                let key = saved == Some(true);
                let check = |changes: serde_json::Value| {
                    let mut consent = serde_json::json!({
                        "revision": 4, "from": "local", "to": "hosted", "providerId": target,
                        "keySaved": key, "discardRetries": true, "fromLocalModel": ModelId::Q4,
                    });
                    consent
                        .as_object_mut()
                        .unwrap()
                        .extend(changes.as_object().unwrap().clone());
                    let consent = serde_json::from_value(consent).unwrap();
                    validate_consent(&current, &next, Some(&consent))
                };
                assert_eq!(check(serde_json::json!({})), Ok(()));
                let other = TARGETS
                    .map(|(id, _)| id)
                    .into_iter()
                    .find(|id| *id != target);
                for mismatch in [
                    serde_json::json!({"providerId": other}),
                    serde_json::json!({"providerId": "elevenlabs-scribe-v2"}),
                    serde_json::json!({"providerId": "deepgram-nova-3"}),
                    serde_json::json!({"keySaved": !key}),
                    serde_json::json!({"keySaved": null}),
                    serde_json::json!({"revision": 3}),
                    serde_json::json!({"discardRetries": false}),
                ] {
                    assert_eq!(
                        check(mismatch.clone()),
                        Err("destination_confirmation_required".into()),
                        "{target} saved={saved:?} accepted {mismatch}"
                    );
                }
                assert!(validate_consent(&current, &next, None).is_err());
            }
        }
    }

    // Keep: launchAtLogin commits only when the OS accepts it; a refusal returns the
    // renderer's prefix, leaves the row and revision unchanged and publishes nothing to
    // the runtime, tray or settings event; a commit publishes exactly the committed
    // update; other fields never touch the OS (AC1 to AC5 at the command seam).
    #[test]
    fn login_item_changes_commit_only_when_registration_succeeds() {
        let other_field = SettingsPatch {
            debug_logging_enabled: Some(true),
            ..Default::default()
        };
        let launch = |on| SettingsPatch {
            launch_at_login: Some(on),
            ..Default::default()
        };
        for (start_on, patch, registration, expected_calls, expected) in [
            (false, launch(true), Ok(()), vec![true], Ok(true)),
            (true, launch(false), Ok(()), vec![false], Ok(false)),
            (
                false,
                launch(true),
                Err("denied"),
                vec![true],
                Err("login_item_failed: denied"),
            ),
            (
                true,
                launch(false),
                Err("busy"),
                vec![false],
                Err("login_item_failed: busy"),
            ),
            (false, other_field.clone(), Err("unused"), vec![], Ok(false)),
            (true, other_field, Err("unused"), vec![], Ok(true)),
            (true, launch(true), Err("unused"), vec![], Ok(true)),
        ] {
            let path = crate::storage::test_support::test_database("login-item-seam");
            let storage = crate::storage::test_support::initialized(&path);
            if start_on {
                commit_settings(
                    &storage,
                    0,
                    launch(true),
                    || panic!("unrelated probe"),
                    |_| panic!("input probe"),
                    |_| Ok(()),
                    |_| Ok(()),
                )
                .unwrap();
            }
            let before = storage.read_settings().unwrap();
            let mut calls = Vec::new();
            let mut published = Vec::new();
            let result = commit_settings(
                &storage,
                before.revision,
                patch,
                || panic!("unrelated probe"),
                |_| panic!("input probe"),
                |on| {
                    calls.push(on);
                    registration.map_err(str::to_owned)
                },
                |update| {
                    published.push(update.clone());
                    Ok(())
                },
            );
            assert_eq!(calls, expected_calls);
            let after = storage.read_settings().unwrap();
            match expected {
                Ok(on) => {
                    let update = result.unwrap();
                    assert_eq!(update.current, after);
                    assert_eq!(after.revision, before.revision + 1);
                    assert_eq!(after.settings.launch_at_login, on);
                    assert_eq!(published, vec![update]);
                }
                Err(message) => {
                    assert_eq!(result.unwrap_err(), message);
                    assert_eq!(after, before);
                    assert_eq!(published, Vec::new());
                }
            }
            drop(storage);
            crate::storage::test_support::cleanup(&path);
        }
    }

    // Keep: native settings persist independently of absent, incomplete or malformed receipts.
    #[test]
    fn settings_survive_reopen_without_changing_legacy_rows() {
        for status in ["missing", "state_imported", "complete", "malformed"] {
            let receipt = match status {
                "missing" => None,
                "malformed" => Some("{broken".to_owned()),
                _ => Some(
                    serde_json::json!({
                        "migrationId": "echo.localStorage.v1", "status": status,
                        "settingsRevision": 1, "historyRevision": 1, "importedCount": 1,
                        "skippedExpiredCount": 0, "skippedDuplicateCount": 0,
                        "sourceChecksum": "fnv1a64:0000000000000000", "persistedChecksum": "unchanged",
                        "sourcePreserved": true
                    })
                    .to_string(),
                ),
            };
            let directory =
                std::env::temp_dir().join(format!("echo-settings-{}", uuid::Uuid::new_v4()));
            let path = directory.join("echo.sqlite3");
            let storage = EchoStorage::open(&path).unwrap();
            storage.initialize().unwrap();
            let initial = read_authorized_settings(Ok(()), &storage).unwrap();
            assert_eq!(initial.revision, 0);
            assert_eq!(initial.settings, PersistedSettings::default());
            if let Some(receipt) = &receipt {
                rusqlite::Connection::open(&path).unwrap().execute(
                    "INSERT INTO legacy_migrations VALUES('echo.localStorage.v1',?1,'unchanged',?2,'original')",
                    [status, receipt.as_str()],
                ).unwrap();
            }
            let saved = storage
                .update_settings(
                    0,
                    SettingsPatch {
                        debug_logging_enabled: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap();
            let updated = storage
                .update_settings(
                    saved.current.revision,
                    SettingsPatch {
                        language: crate::storage::PatchValue::Value(Some("en".into())),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert!(updated.current.settings.debug_logging_enabled);
            let record: crate::storage::TranscriptRecord = serde_json::from_value(serde_json::json!({
                "id": "retained", "text": "saved native record", "createdAt": storage.current_timestamp().unwrap(),
                "durationMs": 1000, "providerId": "groq-whisper-turbo", "source": "desktop",
                "insertionMode": "copied", "audio": {"mimeType": "audio/wav", "byteSize": 4096},
                "timings": {"recordingMs": 1000.0, "blobReadyMs": 0.0, "uploadMs": 10.0, "stopToTranscriptMs": 20.0}
            })).unwrap();
            let saved_record = storage.append_transcript(record).unwrap();
            drop(storage);
            let reopened = EchoStorage::open(&path).unwrap();
            reopened.initialize().unwrap();
            assert_eq!(
                read_authorized_settings(Ok(()), &reopened).unwrap(),
                updated.current
            );
            assert_eq!(
                reopened.get_transcript("retained").unwrap(),
                saved_record.transcript
            );
            let rows: Vec<(String, String, String, String, String)> = rusqlite::Connection::open(&path).unwrap()
                .prepare("SELECT migration_id,status,source_checksum,receipt_json,updated_at FROM legacy_migrations").unwrap()
                .query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).unwrap()
                .collect::<Result<_, _>>().unwrap();
            assert_eq!(
                rows,
                receipt
                    .into_iter()
                    .map(|value| (
                        "echo.localStorage.v1".into(),
                        status.into(),
                        "unchanged".into(),
                        value,
                        "original".into()
                    ))
                    .collect::<Vec<_>>()
            );
            drop(reopened);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    /// The app a dashboard saves the mode in, with a key store that counts every use.
    struct ModeApp {
        app: tauri::App<tauri::test::MockRuntime>,
        store: crate::services::credentials::tests::CountingStore,
        published: Arc<std::sync::Mutex<Vec<Vec<SettingsField>>>>,
        root: tempfile::TempDir,
    }

    impl ModeApp {
        fn new() -> Self {
            use crate::services::credentials::{tests::CountingStore, CredentialService};
            let root = tempfile::tempdir().unwrap();
            let store = CountingStore::default();
            let path = root.path().join("settings.sqlite3");
            let app = tauri::test::mock_builder()
                .manage(crate::storage::test_support::initialized(&path))
                .manage(CredentialService::new(store.clone()))
                .manage(Arc::new(LocalModels::new(root.path().into())))
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            for label in ["dashboard", "overlay"] {
                tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                    .build()
                    .unwrap();
            }
            Self {
                app,
                store,
                published: Default::default(),
                root,
            }
        }

        fn saved(&self) -> SettingsEnvelope {
            self.app.state::<EchoStorage>().read_settings().unwrap()
        }

        fn mode(&self, key: &str) -> serde_json::Value {
            serde_json::to_value(self.saved()).unwrap()["settings"][key].clone()
        }

        fn epoch(&self) -> u64 {
            self.app.state::<Arc<LocalModels>>().engine.epoch()
        }

        /// Saves as the window `label` does on the platform `os`.
        fn save(
            &self,
            os: &str,
            label: &str,
            revision: u64,
            patch: serde_json::Value,
        ) -> Result<SettingsUpdate, String> {
            let published = self.published.clone();
            tauri::async_runtime::block_on(update_settings_on(
                os,
                revision,
                serde_json::from_value(patch).unwrap(),
                None,
                self.app.get_webview_window(label).unwrap(),
                || panic!("helper probe"),
                move |_, update| {
                    let fields = update.changed_fields.clone();
                    published.lock().unwrap().push(fields);
                    Ok(())
                },
            ))
        }
    }

    // Keep: a changed mode is a changed destination of the next recording. It fences what waits
    // for the old one, and it neither chooses a model nor asks for a key.
    #[test]
    fn a_changed_scribe_mode_advances_the_destination_and_touches_no_key() {
        a_changed_mode_advances_the_destination("scribeMode");
    }

    #[test]
    fn a_changed_deepgram_mode_advances_the_destination_and_touches_no_key() {
        a_changed_mode_advances_the_destination("deepgramMode");
    }

    fn a_changed_mode_advances_the_destination(key: &str) {
        use serde_json::json;
        let field: SettingsField = serde_json::from_value(json!(key)).unwrap();
        let f = ModeApp::new();
        let epochs = Arc::<std::sync::Mutex<Vec<String>>>::default();
        let told = epochs.clone();
        let overlay = f.app.get_webview_window("overlay").unwrap();
        tauri::Listener::listen(&overlay, "echo-destination-epoch", move |event| {
            told.lock().unwrap().push(event.payload().to_owned());
        });
        let before = f.saved();
        let live = json!({ key: "live" });
        let stale = "settings revision conflict: expected 1, actual 0";
        for (label, revision, expected) in [
            ("overlay", 0, "window_not_authorized"),
            ("dashboard", 1, stale),
        ] {
            let refused = f.save("macos", label, revision, live.clone());
            assert_eq!(refused.unwrap_err(), expected);
        }
        let models = f.app.state::<Arc<LocalModels>>();
        let dictation = models.engine.admit(None).unwrap();
        let busy = f.save("macos", "dashboard", 0, live.clone());
        assert_eq!(busy.unwrap_err(), "dictation_busy");
        drop(dictation);
        assert_eq!((f.saved(), f.epoch()), (before.clone(), 0));

        for (patch, epoch, changed) in [
            (live.clone(), 1, vec![field.clone()]),
            (live, 1, vec![]),
            (
                json!({"debugLoggingEnabled": true}),
                1,
                vec![SettingsField::DebugLoggingEnabled],
            ),
            (json!({ key: "regular" }), 2, vec![field]),
        ] {
            let revision = f.saved().revision;
            let update = f.save("macos", "dashboard", revision, patch.clone());
            let update = update.unwrap();
            assert_eq!(update.changed_fields, changed, "{patch}");
            assert_eq!(update.current.settings.provider_id, "groq-whisper-turbo");
            assert_eq!(f.epoch(), epoch, "{patch}");
            assert_eq!(f.published.lock().unwrap().pop(), Some(changed));
        }
        assert_eq!(*epochs.lock().unwrap(), ["1", "2"]);
        assert!(f.store.calls().is_empty(), "a key was read");
    }

    // Keep: only a Mac can choose Live. Elsewhere a row that came from a Mac keeps its choice
    // through every other save, and can go back to Regular.
    #[test]
    fn live_can_be_chosen_only_on_a_mac_and_is_kept_elsewhere() {
        use serde_json::json;
        for (os, key, refusal) in [
            ("windows", "scribeMode", "scribe_live_unavailable"),
            ("linux", "scribeMode", "scribe_live_unavailable"),
            ("windows", "deepgramMode", "deepgram_live_unavailable"),
            ("linux", "deepgramMode", "deepgram_live_unavailable"),
        ] {
            let f = ModeApp::new();
            let before = f.saved();
            let live = json!({ key: "live", "debugLoggingEnabled": true });
            let refused = f.save(os, "dashboard", 0, live.clone());
            assert_eq!(refused.unwrap_err(), refusal, "{os}");
            assert_eq!((f.saved(), f.epoch()), (before, 0), "{os}");
            assert!(f.published.lock().unwrap().is_empty());

            // The row of a Mac, as a restored backup brings it.
            rusqlite::Connection::open(f.root.path().join("settings.sqlite3"))
                .unwrap()
                .execute(
                    "UPDATE settings SET value_json=json_set(value_json,'$.'||?1,'live')",
                    [key],
                )
                .unwrap();
            for patch in [
                json!({"debugLoggingEnabled": true}),
                json!({"providerId": "elevenlabs-scribe-v3"}),
                json!({"providerId": "deepgram-nova-3"}),
                json!({"providerId": "groq-whisper-turbo", "scribeKeepFillers": true}),
            ] {
                let revision = f.saved().revision;
                f.save(os, "dashboard", revision, patch.clone()).unwrap();
                assert_eq!(f.mode(key), "live", "{os} {key} {patch}");
            }
            let revision = f.saved().revision;
            assert!(f.save(os, "dashboard", revision, live).is_err());
            let regular = json!({ key: "regular" });
            f.save(os, "dashboard", revision, regular).unwrap();
            assert_eq!(f.mode(key), "regular", "{os}");
            assert!(f.store.calls().is_empty(), "a key was read");
        }
    }
}
