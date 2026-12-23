//! Initialized native settings reads and dashboard-only revision-checked updates.

use crate::providers::ProviderId;
use crate::services::local_models::{LocalModels, ModelId};
use crate::storage::{LocalModel, PersistedSettings, TranscriptionSource};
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
    require_dashboard(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let app = window.app_handle();
        let models = app.state::<std::sync::Arc<crate::services::local_models::LocalModels>>();
        let transition = (patch.transcription_source.is_some()
            || patch.provider_id.is_some()
            || patch.local_model.is_some()
            || patch.apple_speech_locale.is_some())
        .then(|| models.engine.transition())
        .transpose()?;
        let mut verified = None;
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
            if destination(&current.settings) != destination(&next) {
                match destination(&next) {
                    Destination::Hosted(_) => (),
                    Destination::Parakeet(id) => {
                        if !helper_available() {
                            return Err("local_unavailable".into());
                        }
                        verified = Some(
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
        if let Some(model) = verified.as_ref() {
            model.check().map_err(|_| "local_unavailable")?;
        }
        let credentials = app.try_state::<crate::services::credentials::CredentialService>();
        let _changes: Vec<_> = patch
            .provider_key_statuses
            .iter()
            .flatten()
            .filter(|(_, status)| *status == "invalid")
            .filter_map(|(id, _)| {
                let provider = ProviderId::try_from(id.as_str()).ok()?;
                credentials.as_ref()?.polish.speech_change(provider)
            })
            .collect();
        commit_settings(
            &window.state::<EchoStorage>(),
            expected_revision,
            patch,
            crate::platform::voice_isolation_available,
            |id| matches!(crate::audio::inputs::preferred_device(id), Ok(Some(_))),
            |on| login_item::set_registered(app, on),
            |update| {
                let mut unloaded = Ok(());
                if destination(&update.previous.settings) != destination(&update.current.settings) {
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
                    if update.previous.settings.selected_parakeet().is_some() {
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
}
