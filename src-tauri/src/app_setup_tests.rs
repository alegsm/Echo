use super::*;
use crate::providers::ProviderId;
use crate::services::credentials::{tests::CountingStore, CredentialService, CredentialStore};
use crate::storage::test_support::{
    cleanup, initialized, select_groq_row, test_database, transcript,
};
use crate::storage::{EchoStorage, PersistedSettings};
use crate::test_support::clear_child_environment;

fn app(store: CountingStore) -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .manage(EchoRuntime::default())
        .manage(CredentialService::new(store))
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap()
}

fn stale_receipts(directory: &std::path::Path) {
    for words in [
        ["identity", "migration", "v1"],
        ["local", "relocation", "v1"],
    ] {
        std::fs::write(
            directory.join(format!(".{}.json", words.join("-"))),
            b"invalid JSON",
        )
        .unwrap();
    }
}

// Keep: production bootstrap, SQLite, runtime settings and authorized command use no secrets.
#[test]
fn credentials_bootstrap_and_authorized_presence_never_access_the_store() {
    const CHILD: &str = "ECHO_TEST_STARTUP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for environment_present in [false, true] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            clear_child_environment(&mut child).env(CHILD, "1").args([
                "--exact",
                "app_setup::tests::credentials_bootstrap_and_authorized_presence_never_access_the_store",
                "--nocapture",
            ]);
            if environment_present {
                for name in [
                    "GROQ_API_KEY",
                    "OPENAI_API_KEY",
                    "XAI_API_KEY",
                    "ELEVENLABS_API_KEY",
                    "DEEPGRAM_API_KEY",
                    "MISTRAL_API_KEY",
                ] {
                    child.env(name, "<redacted>");
                }
            }
            assert!(child.status().unwrap().success(), "startup child failed");
        }
        return;
    }
    for mode in ["literal", "env"] {
        for marker in [None, Some(false), Some(true)] {
            for (item, selection) in [
                ("missing", None),
                ("present", None),
                ("denied", None),
                ("missing", Some(("legacy", Some((true, "invalid"))))),
                ("present", Some(("legacy", Some((false, "unchecked"))))),
                ("denied", Some(("speech", None))),
            ] {
                let path = test_database("bootstrap");
                let directory = path.parent().unwrap();
                let storage = initialized(&path);
                storage
                    .append_transcript(transcript("retained", "9998-01-01T00:00:00Z"))
                    .unwrap();
                let mut row =
                    crate::storage::test_support::legacy_settings(&PersistedSettings::default());
                row["providerCredentialModes"] = serde_json::json!({});
                row["providerId"] = ProviderId::OpenAiTranscribe.as_str().into();
                for account in ProviderId::accounts() {
                    row["providerCredentialModes"][account] = mode.into();
                    row["providerKeyStatuses"][account] = "valid".into();
                    if let Some(saved) = marker {
                        row["providerKeySaved"][account] = saved.into();
                    }
                }
                if marker.is_none() {
                    row.as_object_mut().unwrap().remove("providerKeySaved");
                }
                let original = row.to_string();
                let connection = rusqlite::Connection::open(&path).unwrap();
                connection
                    .execute("UPDATE settings SET revision=7,value_json=?1", [&original])
                    .unwrap();
                drop(connection);
                drop(storage);
                if let Some((slot, metadata)) = selection {
                    select_groq_row(&path, slot, metadata);
                }
                let anthropic = item == "missing" && marker == Some(true);
                if anthropic {
                    let connection = rusqlite::Connection::open(&path).unwrap();
                    let row = "INSERT INTO provider_credentials(provider,slot,saved,status)
                               VALUES('anthropic','legacy',1,'unchecked')";
                    connection.execute(row, []).unwrap();
                }
                // The selected item describes Groq. Every other key keeps the row's metadata.
                let speech = (marker.unwrap_or(mode == "literal"), "valid");
                let groq = selection.and_then(|(_, legacy)| legacy).unwrap_or(speech);
                stale_receipts(directory);
                let store = CountingStore::default();
                for provider in ProviderId::ALL {
                    if item == "present" {
                        store
                            .write("app.echostt.desktop", provider, "synthetic-fixture")
                            .unwrap();
                    }
                }
                store.deny_reads(item == "denied");
                store.reset_calls();
                let app = app(store.clone());
                let injected = app.state::<CredentialService>().inner() as *const CredentialService;
                let boot = bootstrap(&app, directory).unwrap();
                assert!(
                    store.calls().is_empty(),
                    "startup accessed the store: {:?}",
                    store.calls()
                );
                assert!(std::ptr::eq(
                    injected,
                    app.state::<CredentialService>().inner()
                ));
                assert_eq!(boot.revision, 7);
                assert_eq!(
                    app.state::<EchoRuntime>()
                        .desktop_snapshot()
                        .unwrap()
                        .snapshot
                        .active_provider_id,
                    ProviderId::OpenAiTranscribe.as_str()
                );
                let dashboard =
                    tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
                        .build()
                        .unwrap();
                let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
                    .build()
                    .unwrap();
                assert_eq!(
                    tauri::async_runtime::block_on(
                        commands::credentials::provider_api_key_presence(overlay)
                    ),
                    Err("window_not_authorized".into())
                );
                for _ in 0..2 {
                    // Opening Transcription or AI Correction reads this and the presence below.
                    let cached = app.state::<CredentialService>().polish.snapshot().unwrap();
                    let cached = commands::provider_credentials::describe(app.handle(), cached);
                    let cached = serde_json::to_value(cached).unwrap();
                    let saved =
                        serde_json::json!([groq.0, speech.0, speech.0, speech.0, anthropic]);
                    let rows = cached["entries"].as_array().unwrap();
                    assert_eq!(rows.len(), 5);
                    for (row, saved) in rows.iter().zip(saved.as_array().unwrap()) {
                        assert_eq!(row["presence"], "unknown");
                        assert_eq!(row["access"], "unchecked");
                        assert_eq!(row["saved"], *saved, "{row}");
                    }
                    let slot = selection.map(|(slot, _)| slot);
                    assert_eq!(cached["groqItem"], serde_json::json!(slot));
                    assert!(cached["comparison"].is_null());
                    assert!(cached["operation"].is_null());
                    let presence = tauri::async_runtime::block_on(
                        commands::credentials::provider_api_key_presence(dashboard.clone()),
                    )
                    .unwrap();
                    let settings = app.state::<EchoStorage>().read_settings().unwrap().settings;
                    for provider in ProviderId::ALL {
                        let selected = provider == ProviderId::GroqWhisperTurbo;
                        let (saved, status) = if selected { groq } else { speech };
                        assert_eq!(presence[provider.as_str()], saved);
                        assert_eq!(settings.provider_key_saved[provider.account()], saved);
                        assert_eq!(settings.provider_key_statuses[provider.account()], status);
                    }
                }
                assert!(
                    store.calls().is_empty(),
                    "startup or presence accessed the store: {:?}",
                    store.calls()
                );
                assert_eq!(
                    app.state::<EchoStorage>()
                        .list_history(10, None)
                        .unwrap()
                        .records
                        .len(),
                    1
                );
                let connection = rusqlite::Connection::open(&path).unwrap();
                let raw: String = connection
                    .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(raw, original, "bootstrap must not rewrite saved metadata");
                drop(connection);
                drop(dashboard);
                drop(app);
                cleanup(&path);
            }
        }
    }
}

const SCRIBE_V3: &str = "elevenlabs-scribe-v3";
/// Every provider ID the build before Scribe v3 accepts in a settings row.
const PRE_V3_IDS: [&str; 6] = [
    "groq-whisper-turbo",
    "openai-gpt-4o-mini-transcribe",
    "xai-stt",
    "elevenlabs-scribe-v2",
    "deepgram-nova-3",
    "mistral-voxtral-3",
];

fn saved_row(path: &std::path::Path) -> (u64, String) {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT revision,value_json FROM settings", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
}

/// A disposable database with one History row whose saved destination names `id`.
fn hosted_speech_database(id: &str, local: bool) -> std::path::PathBuf {
    let path = test_database("hosted-speech");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("retained", "9998-01-01T00:00:00Z"))
        .unwrap();
    if local {
        storage
            .update_settings(
                0,
                crate::storage::SettingsPatch {
                    transcription_source: Some(crate::storage::TranscriptionSource::Local),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    drop(storage);
    let mut row: serde_json::Value = serde_json::from_str(&saved_row(&path).1).unwrap();
    row["providerId"] = id.into();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE settings SET value_json=?1", [row.to_string()])
        .unwrap();
    path
}

// Keep: bootstrap runs before either window opens, so an ID it refuses blocks startup even
// while Local is active. Neither outcome may rewrite the row or touch the credential store.
#[test]
fn hosted_speech_bootstrap_accepts_every_known_id_and_refuses_unknown_without_rewriting() {
    let mut refused = Vec::new();
    for id in PRE_V3_IDS
        .into_iter()
        .chain([SCRIBE_V3, "elevenlabs-scribe-unknown"])
    {
        for local in [false, true] {
            let path = hosted_speech_database(id, local);
            for key_saved in [false, true] {
                // Scribe v3 reads the key saved for Scribe v2.
                let account = if id == SCRIBE_V3 {
                    "elevenlabs-scribe-v2"
                } else {
                    id
                };
                let known = PRE_V3_IDS.contains(&account);
                if known {
                    let mut row: serde_json::Value =
                        serde_json::from_str(&saved_row(&path).1).unwrap();
                    row["providerKeySaved"][account] = key_saved.into();
                    rusqlite::Connection::open(&path)
                        .unwrap()
                        .execute("UPDATE settings SET value_json=?1", [row.to_string()])
                        .unwrap();
                }
                let original = saved_row(&path);
                let store = CountingStore::default();
                // The second start proves that the first one acknowledged nothing.
                for _ in 0..2 {
                    let app = app(store.clone());
                    match bootstrap(&app, path.parent().unwrap()) {
                        Ok(saved) => {
                            assert!(known, "{id} started");
                            let marker = saved.settings.provider_key_saved.get(account);
                            assert_eq!(marker == Some(&true), key_saved, "{id}");
                            // Scribe v2 opens as Scribe v3; the other removed models stay.
                            let moved = id == "elevenlabs-scribe-v2";
                            let opened_as = if moved { SCRIBE_V3 } else { id };
                            assert_eq!(saved.settings.provider_id, opened_as);
                            assert_eq!(saved.settings.moved_from_scribe_v2, moved);
                            let snapshot = app.state::<EchoRuntime>().desktop_snapshot().unwrap();
                            assert_eq!(snapshot.snapshot.active_provider_id, opened_as);
                        }
                        Err(error) => {
                            assert!(
                                !known,
                                "{id} local={local} key_saved={key_saved} did not start: {error}"
                            );
                            refused.push(format!("{id} local={local}: {error}"))
                        }
                    }
                    assert!(app.webview_windows().is_empty());
                    assert!(store.calls().is_empty());
                    assert_eq!(saved_row(&path), original, "startup rewrote the row");
                }
            }
            cleanup(&path);
        }
    }
    refused.dedup();
    assert_eq!(
        refused,
        [false, true].map(|local| format!(
            "elevenlabs-scribe-unknown local={local}: invalid storage field: providerId"
        ))
    );
}

// Keep: Echo writes key records from now on, so one it cannot read must stop startup with the
// same message as any other unreadable setting, and without touching the row or a key.
#[test]
fn an_unreadable_key_record_stops_startup_and_names_what_it_could_not_read() {
    let path = hosted_speech_database("groq-whisper-turbo", false);
    let database = rusqlite::Connection::open(&path).unwrap();
    let store = CountingStore::default();
    for row in [
        "'groq','polish',1,'valid'",
        "'groq','legacy',1,'expired'",
        "'groq','legacy','yes','valid'",
        "'mistral','legacy',1,'valid'",
    ] {
        database
            .execute_batch(&format!(
                "DELETE FROM provider_credentials; INSERT INTO provider_credentials VALUES({row});"
            ))
            .unwrap();
        let original = saved_row(&path);
        let app = app(store.clone());
        let error = bootstrap(&app, path.parent().unwrap()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid storage field: providerCredentials",
            "{row}"
        );
        assert!(app.webview_windows().is_empty());
        assert!(store.calls().is_empty());
        assert_eq!(saved_row(&path), original);
        let kept: i64 = database
            .query_row("SELECT count(*) FROM provider_credentials", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, 1);
    }
    drop(database);
    cleanup(&path);
}

// Keep: a build without Scribe v3 rejects any row that names it, in the destination or in
// either key map. Key work on v3 and unrelated saves must leave only IDs that build accepts.
#[test]
fn hosted_speech_bootstrap_switching_back_leaves_a_row_the_previous_build_accepts() {
    for local in [false, true] {
        let path = hosted_speech_database(SCRIBE_V3, local);
        let store = CountingStore::default();
        let app = app(store.clone());
        bootstrap(&app, path.parent().unwrap()).unwrap();
        let storage = app.state::<EchoStorage>();
        app.state::<CredentialService>()
            .save(
                &storage,
                ProviderId::try_from(SCRIBE_V3).unwrap(),
                "synthetic-fixture",
                |_| {},
            )
            .unwrap();
        let save = |patch: serde_json::Value| {
            let revision = storage.read_settings().unwrap().revision;
            storage
                .update_settings(revision, serde_json::from_value(patch).unwrap())
                .unwrap()
        };
        let revision = storage.read_settings().unwrap().revision;
        storage
            .update_settings(
                revision,
                crate::storage::test_support::status_patch("elevenlabs-scribe-v2", "valid"),
            )
            .unwrap();
        save(serde_json::json!({"debugLoggingEnabled": true}));
        let row = || serde_json::from_str::<serde_json::Value>(&saved_row(&path).1).unwrap();
        assert_eq!(row()["providerId"], SCRIBE_V3);
        for map in ["providerKeySaved", "providerKeyStatuses"] {
            for id in row()[map].as_object().unwrap().keys() {
                assert!(PRE_V3_IDS.contains(&id.as_str()), "{map} names {id}");
            }
        }
        assert_eq!(row()["providerKeySaved"]["elevenlabs-scribe-v2"], true);
        save(serde_json::json!({"providerId": "deepgram-nova-3"}));
        assert!(!row().to_string().contains(SCRIBE_V3));
        // The previous build reads these two maps and ignores the selection beside them.
        let maps = || {
            [
                row()["providerKeySaved"].clone(),
                row()["providerKeyStatuses"].clone(),
            ]
        };
        let original = maps();
        assert_eq!(original[0]["groq-whisper-turbo"], false);
        select_groq_row(&path, "legacy", Some((true, "valid")));
        save(serde_json::json!({"debugLoggingEnabled": false}));
        assert_eq!(maps(), original);
        drop(app);

        let store = CountingStore::default();
        let app = self::app(store.clone());
        let reopened = bootstrap(&app, path.parent().unwrap()).unwrap();
        assert_eq!(reopened.settings.provider_id, "deepgram-nova-3");
        // Echo restores the selection from its own table and reads neither Groq key for it.
        assert!(reopened.settings.provider_key_saved["groq-whisper-turbo"]);
        assert_eq!(
            reopened.settings.provider_key_statuses["groq-whisper-turbo"],
            "valid"
        );
        assert!(store.calls().is_empty());
        // The selected item is gone. The speech key beside it is never used in its place.
        let groq = ProviderId::GroqWhisperTurbo;
        store
            .write("app.echostt.desktop", groq, "synthetic-speech")
            .unwrap();
        store.reset_calls();
        let service = app.state::<CredentialService>();
        assert!(service
            .resolve(&app.state::<EchoStorage>(), groq, |_| {})
            .is_err());
        assert_eq!(store.calls(), ["construct", "read"]);
        let lost = app.state::<EchoStorage>().read_settings().unwrap().settings;
        assert!(!lost.provider_key_saved["groq-whisper-turbo"]);
        assert_eq!(maps(), original);
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .records[0]
                .record,
            transcript("retained", "9998-01-01T00:00:00Z")
        );
        drop(app);
        cleanup(&path);
    }
}

#[test]
fn polish_credential_events_target_dashboard_and_shutdown_closes_observation() {
    use tauri::Listener;

    let directory = tempfile::tempdir().unwrap();
    let store = CountingStore::default();
    let app = app(store.clone());
    bootstrap(&app, directory.path()).unwrap();
    let (sender, events) = std::sync::mpsc::channel();
    let windows = ["dashboard", "overlay"].map(|label| {
        let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
            .build()
            .unwrap();
        let sender = sender.clone();
        window.listen("echo-provider-credentials", move |_| {
            sender.send(label).unwrap();
        });
        window
    });
    let credentials = app.state::<CredentialService>();
    drop(
        credentials
            .polish
            .change(crate::providers::keys::KeyAddress::GroqSpeech),
    );
    assert_eq!(events.try_iter().collect::<Vec<_>>(), ["dashboard"]);
    shutdown_application(app.handle());
    assert!(matches!(credentials.polish.snapshot(), Err("closed")));
    assert!(store.calls().is_empty());
    drop(windows);
}

#[test]
fn hosted_polish_status_is_dashboard_only_and_shutdown_revokes_frozen_authority() {
    use crate::services::{
        credentials::polish::fixture_saved,
        polish::{Action, Dispatch, HostedModel},
    };
    use crate::storage::Strength;
    use tauri::Listener;
    let dir = tempfile::tempdir().unwrap();
    let store = CountingStore::default();
    let app = app(store.clone());
    bootstrap(&app, dir.path()).unwrap();
    let models = LocalModels::new(dir.path().into());
    initialize_polish(&app, dir.path().into(), &models);
    let polish = app.state::<Polish>();
    let initial = polish.request(Action::Read, "").unwrap();
    assert!(polish.ready().is_none() && store.calls().is_empty());
    let (tx, events) = std::sync::mpsc::channel();
    let windows = ["dashboard", "overlay"].map(|label| {
        let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
            .build()
            .unwrap();
        let tx = tx.clone();
        window.listen("echo-polish-status", move |event| {
            tx.send((label, event.payload().to_owned())).unwrap()
        });
        window
    });
    let (tx, ends) = std::sync::mpsc::channel();
    for window in &windows {
        let (tx, label) = (tx.clone(), window.label().to_owned());
        window.listen("echo-correction-ended", move |event| {
            // An event that comes late finds no reader once this test has ended.
            let _ = tx.send((label.clone(), event.payload().to_owned()));
        });
    }
    let mut ended = polish.ended();
    // One event per end. An event for the dashboard too would be read as the next end.
    let mut told_overlay = |activation: u64| {
        let end = ends.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(end.unwrap(), ("overlay".into(), activation.to_string()));
        assert_eq!(*ended.borrow_and_update(), activation);
    };
    let credentials = app.state::<CredentialService>();
    let saved_key = || {
        fixture_saved(
            &credentials,
            &app.state::<EchoStorage>(),
            &models.engine,
            crate::providers::keys::KeyAddress::GroqLegacy,
        )
    };
    let generation = saved_key();
    assert!(polish.ready().is_none());
    store.reset_calls();
    let activate = |status: &str, key: &str| {
        polish
            .use_hosted(
                &credentials,
                &app.state::<EchoStorage>(),
                HostedModel::Gpt,
                status,
                key.into(),
            )
            .unwrap()
    };
    let active = activate(&initial.generation, &generation);
    let (label, payload) = events.try_recv().unwrap();
    assert_eq!(label, "dashboard");
    assert!(!payload.contains("fixture"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        serde_json::json!(active)
    );
    assert!(events.try_recv().is_err());
    // The overlay learns the number of each activation that ended and nothing else. Saved
    // instructions end nothing. A key that is about to change ends the activation before the
    // change itself, and Off and a switch end one each. Those two also send the dashboard a status
    // from this thread, and Tauri forgets the target of an event for a Rust listener when another
    // thread emits meanwhile. The status was checked above and stays silent from here.
    polish.silence_status();
    let storage = app.state::<EchoStorage>();
    let ready = polish.ready().unwrap();
    let mut next = storage.polish_preferences().unwrap();
    assert_ne!(next.strength, Strength::Medium);
    next.strength = Strength::Medium;
    polish
        .save_preferences(&storage, next, &active.generation, None)
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&ready, &polish.ready().unwrap()));
    assert!(!ready.revoked());
    assert_eq!(*polish.ended().borrow(), 0);
    let change = credentials
        .polish
        .change(crate::providers::keys::KeyAddress::GroqLegacy);
    told_overlay(1);
    drop(change);
    let generation = saved_key();
    let status = || polish.request(Action::Read, "").unwrap().generation;
    activate(&status(), &generation);
    polish.request(Action::Off, &status()).unwrap();
    told_overlay(2);
    activate(&status(), &generation);
    activate(&status(), &generation);
    told_overlay(3);
    store.reset_calls();
    let frozen = polish.ready().unwrap();
    let markers = std::sync::Arc::new(initialized(&dir.path().join("echo.sqlite3")));
    let dictate = || {
        let job = Dispatch {
            markers: Some(markers.clone()),
            ..Dispatch::fixture()
        };
        let next = frozen.correct_for("we visit a friend", vec![], None, job);
        assert!(tauri::async_runtime::block_on(next).is_none());
    };
    // Before shutdown the same dictation reads the key. No fake provider is set, so it ends there.
    dictate();
    assert_eq!(store.calls(), ["construct", "read"]);
    store.reset_calls();
    shutdown_application(app.handle());
    assert!(polish.ready().is_none());
    dictate();
    assert!(store.calls().is_empty());
    // The overlay still learns of the activation that shutdown ended. Nothing can end after it, so
    // the task that tells the overlay stops and lets go of the application.
    told_overlay(4);
    assert!(ended.has_changed().is_err(), "the task still waits");
    drop(windows);
}

// Keep: unrelated source databases never restore absent current data.
#[test]
fn bootstrap_opens_only_current_storage_without_restoring_other_directories() {
    let root_path = test_database("current-only");
    let root = root_path.parent().unwrap();
    let sources = [
        root.join("roaming/app.echostt.desktop/echo.sqlite3"),
        root.join("previous-install/echo.sqlite3"),
    ];
    for source_path in &sources {
        let source = initialized(source_path);
        source
            .append_transcript(transcript("source", "9998-01-01T00:00:00Z"))
            .unwrap();
    }
    let directory = root.join("local/app.echostt.desktop");
    std::fs::create_dir_all(&directory).unwrap();
    stale_receipts(&directory);
    let store = CountingStore::default();
    let app = app(store.clone());
    bootstrap(&app, &directory).unwrap();
    assert!(app
        .state::<EchoStorage>()
        .list_history(10, None)
        .unwrap()
        .records
        .is_empty());
    assert!(store.calls().is_empty());
    drop(app);
    for source_path in &sources {
        assert_eq!(
            initialized(source_path)
                .list_history(10, None)
                .unwrap()
                .records
                .len(),
            1
        );
    }
    cleanup(&root_path);
}

// Keep: a renderer command that reads unmanaged state panics, and inside a WebView2
// callback that panic aborts Echo. Tauri's own startup step must build no window from
// tauri.conf.json; create_startup_windows builds both except on a hidden login launch,
// where only the overlay is created, and created windows read the managed storage.
// The order of the calls inside setup_application is not driven here.
#[test]
fn windows_are_created_only_after_startup_manages_command_state() {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    let cases = [
        ("normal launch, background off", false, false, true),
        ("normal launch, background on", false, true, true),
        ("login launch, background off", true, false, true),
        ("login launch, background on", true, true, false),
    ];
    for (case, launched_at_login, run_in_background, expects_dashboard) in cases {
        let path = test_database("window-order");
        let directory = path.parent().unwrap();
        let storage = initialized(&path);
        if run_in_background {
            let current = storage.read_settings().unwrap();
            storage
                .update_settings(
                    current.revision,
                    crate::storage::SettingsPatch {
                        run_in_background: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        drop(storage);

        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().app.windows =
            serde_json::from_value(config["app"]["windows"].clone()).unwrap();
        let mut app = tauri::test::mock_builder()
            .manage(EchoRuntime::default())
            .manage(CredentialService::new(CountingStore::default()))
            .manage(background_mode::DeferredDashboard::default())
            .build(context)
            .unwrap();
        // Runs the step in which Tauri builds every config window it is asked to create.
        #[allow(deprecated)]
        app.run_iteration(|_, _| {});
        assert!(
            app.webview_windows().is_empty(),
            "{case}: Tauri built a window before startup managed the state its commands read"
        );
        let persisted = bootstrap(&app, directory).unwrap();
        let dashboard_visible = background_mode::dashboard_visible_at_start(
            launched_at_login,
            &app.state::<EchoRuntime>(),
        );
        assert_eq!(dashboard_visible, expects_dashboard, "{case}");
        create_startup_windows(&app, dashboard_visible).unwrap();
        let expected_labels: &[&str] = if expects_dashboard {
            &["overlay", "dashboard"]
        } else {
            &["overlay"]
        };
        assert_eq!(app.webview_windows().len(), expected_labels.len(), "{case}");
        for &label in expected_labels {
            // The read get_persisted_settings makes, which found no storage and panicked.
            let window = app.get_webview_window(label).unwrap();
            assert_eq!(
                window.state::<EchoStorage>().read_settings().unwrap(),
                persisted,
                "{case}: {label}"
            );
        }
        assert_eq!(
            app.get_webview_window("dashboard").is_some(),
            expects_dashboard,
            "{case}"
        );
        drop(app);
        cleanup(&path);
    }
}

fn config_windows() -> Vec<tauri::utils::config::WindowConfig> {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    serde_json::from_value(config["app"]["windows"].clone()).unwrap()
}

fn count_dashboard_window_created(
    app: &tauri::App<tauri::test::MockRuntime>,
) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tauri::Listener;

    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    app.listen("tauri://window-created", move |event| {
        if serde_json::from_str::<serde_json::Value>(event.payload())
            .ok()
            .and_then(|value| {
                value
                    .get("label")
                    .and_then(|label| label.as_str())
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("dashboard")
        {
            seen.fetch_add(1, Ordering::SeqCst);
        }
    });
    count
}

fn hidden_login_app(
    name: &str,
    windows: Vec<tauri::utils::config::WindowConfig>,
) -> (tauri::App<tauri::test::MockRuntime>, std::path::PathBuf) {
    let path = login_database(name);
    let app = login_app(&path, windows, CountingStore::default());
    assert!(app.get_webview_window("dashboard").is_none());
    (app, path)
}

/// A database whose login launch starts hidden, with one History row.
fn login_database(name: &str) -> std::path::PathBuf {
    let path = test_database(name);
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("pre-open dictation", "9998-01-01T00:00:00Z"))
        .unwrap();
    let persisted = storage.read_settings().unwrap();
    storage
        .update_settings(
            persisted.revision,
            crate::storage::SettingsPatch {
                run_in_background: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    drop(storage);
    path
}

/// Echo as a login launch leaves it, before anything opens the dashboard.
fn login_app(
    path: &std::path::Path,
    windows: Vec<tauri::utils::config::WindowConfig>,
    store: CountingStore,
) -> tauri::App<tauri::test::MockRuntime> {
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().app.windows = windows;
    let app = tauri::test::mock_builder()
        .manage(EchoRuntime::default())
        .manage(CredentialService::new(store))
        .manage(background_mode::DeferredDashboard::default())
        .manage(updater::UpdaterService::<updater::ProductionPending>::new(
            |_| {},
        ))
        .build(context)
        .unwrap();
    bootstrap(&app, path.parent().unwrap()).unwrap();
    let dashboard_visible =
        background_mode::dashboard_visible_at_start(true, &app.state::<EchoRuntime>());
    create_startup_windows(&app, dashboard_visible).unwrap();
    app
}

// Keep: of the removed models only Scribe v2 opens the dashboard on a login launch, and it
// does so on every launch until a model is saved. Opening it again reuses the one window,
// closing keeps its normal behaviour, and no key is touched.
#[test]
fn an_unaccepted_scribe_move_opens_one_dashboard_on_every_login_launch() {
    use std::sync::atomic::Ordering;

    for id in PRE_V3_IDS.into_iter().chain([SCRIBE_V3]) {
        for local in [false, true] {
            let path = login_database("scribe-move-login");
            let storage = initialized(&path);
            if local {
                let patch = crate::storage::SettingsPatch {
                    transcription_source: Some(crate::storage::TranscriptionSource::Local),
                    ..Default::default()
                };
                storage.update_settings(1, patch).unwrap();
            }
            drop(storage);
            let mut row: serde_json::Value = serde_json::from_str(&saved_row(&path).1).unwrap();
            row["providerId"] = id.into();
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute("UPDATE settings SET value_json=?1", [row.to_string()])
                .unwrap();
            let original = saved_row(&path);
            let store = CountingStore::default();
            let moved = id == "elevenlabs-scribe-v2";
            for launch in 0..2 {
                let app = login_app(&path, config_windows(), store.clone());
                let shown = app.get_webview_window("dashboard").is_some();
                assert_eq!(shown, moved, "{id} local={local} launch {launch}");
                if moved {
                    let created = count_dashboard_window_created(&app);
                    for _ in 0..2 {
                        assert!(background_mode::open_dashboard(app.handle()).is_none());
                    }
                    assert_eq!(created.load(Ordering::SeqCst), 0);
                    assert_eq!(app.webview_windows().len(), 2);
                    assert_eq!(
                        background_mode::close_action(&app.state::<EchoRuntime>()),
                        CloseAction::Hide
                    );
                }
                assert!(store.calls().is_empty());
                assert_eq!(saved_row(&path), original, "startup rewrote the row");
            }
            if moved {
                let app = login_app(&path, config_windows(), store.clone());
                let patch = crate::storage::SettingsPatch {
                    provider_id: Some(SCRIBE_V3.into()),
                    ..Default::default()
                };
                app.state::<EchoStorage>()
                    .update_settings(original.0, patch)
                    .unwrap();
                drop(app);
                let app = login_app(&path, config_windows(), store.clone());
                assert!(app.get_webview_window("dashboard").is_none());
            }
            cleanup(&path);
        }
    }
}

// Keep: hidden login startup builds only the overlay; first open through either
// show_dashboard or Open Echo builds and configures one dashboard with live state
// and window authorization, and later opens reuse it.
#[test]
fn hidden_login_startup_defers_dashboard_until_first_open() {
    use std::sync::atomic::Ordering;

    for caller in ["show_dashboard", "tray_open_menu"] {
        let (app, path) = hidden_login_app("hidden-login", config_windows());
        let created = count_dashboard_window_created(&app);
        assert!(app.get_webview_window("overlay").is_some());
        assert!(
            app.get_webview_window("dashboard").is_none(),
            "{caller}: hidden login launch must not create the dashboard at startup"
        );

        let build = match caller {
            "show_dashboard" => background_mode::open_dashboard(app.handle()),
            "tray_open_menu" => background_mode::dispatch_menu_event(
                app.handle(),
                tauri::menu::MenuEvent {
                    id: tauri::menu::MenuId::new("tray-open"),
                },
            ),
            _ => unreachable!(),
        };
        tauri::async_runtime::block_on(build.expect("first open should start one build")).unwrap();

        assert_eq!(created.load(Ordering::SeqCst), 1, "{caller}");
        assert_eq!(app.webview_windows().len(), 2, "{caller}");
        let dashboard = app.get_webview_window("dashboard").unwrap();
        let overlay = app.get_webview_window("overlay").unwrap();
        assert!(
            dashboard
                .state::<EchoStorage>()
                .read_settings()
                .unwrap()
                .settings
                .run_in_background,
            "{caller}"
        );
        assert_eq!(
            dashboard
                .state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .records
                .len(),
            1,
            "{caller}"
        );
        assert!(
            dashboard.state::<EchoRuntime>().desktop_snapshot().is_ok(),
            "{caller}"
        );
        assert_eq!(
            dashboard.state::<updater::UpdaterService>().status().status,
            updater::UpdateStatus::None,
            "{caller}"
        );
        assert!(
            tauri::async_runtime::block_on(commands::credentials::provider_api_key_presence(
                dashboard.clone()
            ))
            .is_ok(),
            "{caller}"
        );
        assert_eq!(
            tauri::async_runtime::block_on(commands::credentials::provider_api_key_presence(
                overlay
            )),
            Err("window_not_authorized".into()),
            "{caller}"
        );

        // Later opens reuse the existing dashboard synchronously without starting a new build.
        assert!(
            background_mode::open_dashboard(app.handle()).is_none(),
            "{caller}: reopen should present synchronously without spawning a build"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1, "{caller}");
        assert_eq!(app.webview_windows().len(), 2, "{caller}");

        drop(dashboard);
        drop(app);
        cleanup(&path);
    }
}

// Keep: concurrent first opens admit one build and emit one dashboard creation.
#[test]
fn concurrent_first_opens_admit_one_build() {
    use std::sync::atomic::Ordering;

    let (app, path) = hidden_login_app("concurrent-open", config_windows());
    let created = count_dashboard_window_created(&app);
    let callers = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(callers));
    let mut threads = Vec::with_capacity(callers);
    for _ in 0..callers {
        let handle = app.handle().clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            background_mode::open_dashboard(&handle)
        }));
    }
    let mut started = Vec::new();
    for thread in threads {
        if let Some(build) = thread.join().unwrap() {
            started.push(build);
        }
    }
    assert_eq!(
        started.len(),
        1,
        "concurrent first opens must start exactly one dashboard build"
    );
    for build in started {
        tauri::async_runtime::block_on(build).unwrap();
    }
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "concurrent first opens must create the dashboard window once"
    );
    assert!(app.get_webview_window("dashboard").is_some());
    assert!(
        background_mode::open_dashboard(app.handle()).is_none(),
        "open after build completes must reuse the existing dashboard"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1);

    drop(app);
    cleanup(&path);
}

// Keep: a failed lazy dashboard build leaves the overlay running and no dashboard
// registered, and resets state to Deferred so a later open retries.
// Note: MockRuntime cannot build a tray icon or fail after registering a window
// (tray-icon/muda require the OS main thread on macOS), so tray preservation and
// post-registration window cleanup are not exercised here.
#[test]
fn failed_lazy_dashboard_build_leaves_overlay_unchanged_and_retries() {
    use std::sync::atomic::Ordering;

    let windows = config_windows()
        .into_iter()
        .filter(|window| window.label != "dashboard")
        .collect();
    let (app, path) = hidden_login_app("failed-open", windows);
    let created = count_dashboard_window_created(&app);

    for attempt in 1..=2 {
        let build = background_mode::open_dashboard(app.handle())
            .unwrap_or_else(|| panic!("attempt {attempt}: deferred state must admit a build"));
        tauri::async_runtime::block_on(build).unwrap();
        assert!(
            app.get_webview_window("overlay").is_some(),
            "attempt {attempt}: overlay must stay running"
        );
        assert!(
            app.get_webview_window("dashboard").is_none(),
            "attempt {attempt}: no dashboard webview may be registered"
        );
        assert_eq!(
            app.webview_windows().len(),
            1,
            "attempt {attempt}: only overlay may remain registered"
        );
        assert_eq!(
            created.load(Ordering::SeqCst),
            0,
            "attempt {attempt}: failed build must not create a dashboard window"
        );
    }

    drop(app);
    cleanup(&path);
}

// Keep: with the default NotDeferred state and no dashboard window (e.g. a single-instance
// request arriving during setup on a normal start), show_dashboard starts no lazy build.
#[test]
fn show_dashboard_in_not_deferred_state_without_window_builds_nothing() {
    use std::sync::atomic::Ordering;

    let path = test_database("not-deferred");
    let directory = path.parent().unwrap();
    drop(initialized(&path));

    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().app.windows = config_windows();
    let app = tauri::test::mock_builder()
        .manage(EchoRuntime::default())
        .manage(CredentialService::new(CountingStore::default()))
        .manage(background_mode::DeferredDashboard::default())
        .build(context)
        .unwrap();
    let created = count_dashboard_window_created(&app);
    bootstrap(&app, directory).unwrap();
    assert!(app.get_webview_window("dashboard").is_none());

    assert!(
        background_mode::open_dashboard(app.handle()).is_none(),
        "NotDeferred state with no dashboard window must not start a lazy build"
    );
    background_mode::show_dashboard(app.handle());
    assert!(
        app.get_webview_window("dashboard").is_none(),
        "NotDeferred state with no dashboard window must not build a dashboard"
    );
    assert_eq!(created.load(Ordering::SeqCst), 0);

    drop(app);
    cleanup(&path);
}

// Keep: a panicking dashboard build worker unwinds its guard so DeferredDashboard does
// not stay stuck in Building, and unwinding back to Deferred lets a later open retry.
#[test]
fn panicking_dashboard_build_unwinds_guard_and_allows_retry() {
    use std::sync::atomic::Ordering;

    // Real open_dashboard worker path: omitting EchoRuntime panics inside configure_dashboard
    // after the window is built; without the unwind guard, phase stays Building forever.
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().app.windows = config_windows();
    let panicking_app = tauri::test::mock_builder()
        .manage(background_mode::DeferredDashboard::default())
        .build(context)
        .unwrap();
    background_mode::defer_dashboard(panicking_app.handle());

    let build = background_mode::open_dashboard(panicking_app.handle())
        .expect("deferred state must admit a build");
    let result = tauri::async_runtime::block_on(build);
    assert!(
        result.is_err(),
        "omitting EchoRuntime must panic the build worker inside configure_dashboard"
    );
    assert!(
        !background_mode::is_dashboard_building(panicking_app.handle()),
        "a panicking build worker must not leave DeferredDashboard stuck in Building"
    );
    drop(panicking_app);

    // Direct unwind-guard path: because MockRuntime's window.destroy() only queues, also
    // prove that unwinding DashboardBuildGuard resets Building back to Deferred (not
    // NotDeferred) so a subsequent open_dashboard retries and builds the dashboard.
    let (app, path) = hidden_login_app("panic-retry", config_windows());
    let created = count_dashboard_window_created(&app);
    let guard = background_mode::DashboardBuildGuard::try_begin(app.handle())
        .expect("deferred state must admit a build guard");
    assert!(background_mode::is_dashboard_building(app.handle()));
    assert!(
        background_mode::open_dashboard(app.handle()).is_none(),
        "while Building, another open must not start a concurrent build"
    );
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = guard;
        panic!("simulated build worker panic");
    }));
    assert!(unwound.is_err());
    assert!(
        !background_mode::is_dashboard_building(app.handle()),
        "unwinding the guard must clear Building"
    );

    let retry = background_mode::open_dashboard(app.handle())
        .expect("unwinding the guard must reset phase to Deferred so a later open retries");
    tauri::async_runtime::block_on(retry).unwrap();
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert!(app.get_webview_window("dashboard").is_some());

    drop(app);
    cleanup(&path);
}

// Keep: per-second progress neither advances state nor broadcasts desktop envelopes.
#[test]
fn progress_uses_only_the_capture_channel() {
    use crate::audio::{CaptureEvent, CapturePhase, CapturePurpose};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tauri::Listener;
    let app = app(CountingStore::default());
    let runtime = app.state::<EchoRuntime>();
    let broadcasts = Arc::new(AtomicUsize::new(0));
    let seen = broadcasts.clone();
    app.listen("echo-desktop-state", move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
    });
    let mut event = CaptureEvent {
        interrupted: false,
        sealed_at: None,
        microphone_fallback: false,
        voice_isolation_active: false,
        sequence: 1,
        phase: CapturePhase::Recording,
        purpose: Some(CapturePurpose::PushToTalk),
        intent_id: Some("intent".into()),
        session_id: Some("session".into()),
        artifact_id: None,
        outcome: "first_callback",
        error: None,
        has_observed_callback: true,
        callback_count: 1,
        sample_count: 960,
        last_error: None,
        artifact_count: 1,
        artifact_bytes: 0,
        elapsed_ms: 0,
        limit_ms: 600_000,
    };
    publish_capture_state(app.handle(), &runtime, &event);
    let before = runtime.desktop_snapshot().unwrap();
    assert_eq!(broadcasts.load(Ordering::SeqCst), 1);
    event.outcome = "recording_progress";
    for second in 1..=3 {
        event.elapsed_ms = second * 1_000;
        publish_capture_state(app.handle(), &runtime, &event);
    }
    assert_eq!(
        runtime.desktop_snapshot().unwrap().sequence,
        before.sequence
    );
    assert_eq!(broadcasts.load(Ordering::SeqCst), 1);
}

mod recording_levels {
    use super::*;
    use crate::audio::tests::fixtures::{begin, metered_capture, owner};
    use crate::audio::{CancelCapture, CaptureIntent, CapturePurpose, StopCapture};
    use std::sync::mpsc;

    fn begin_level(capture: &DesktopAudioCapture, intent: &str) -> AudioLevel {
        let reservation = capture
            .reserve(
                owner("overlay"),
                CaptureIntent {
                    intent_id: intent.into(),
                    purpose: CapturePurpose::PushToTalk,
                },
            )
            .unwrap();
        let generation = reservation.generation;
        let session = capture.begin(reservation).unwrap();
        AudioLevel {
            generation,
            intent_id: session.intent_id,
            session_id: session.session_id,
            measured_at_ms: 1_000,
            sequence: 1,
            level: 0.5,
        }
    }

    fn scheduled(levels: &Arc<LevelDispatch>) -> (LevelSink, mpsc::Receiver<LevelJob>) {
        let (tx, jobs) = mpsc::channel();
        (levels.level_sink(move |job| tx.send(job).unwrap()), jobs)
    }

    #[test]
    fn held_completion_bounds_drains_across_restart_and_never_replays() {
        let levels = Arc::new(LevelDispatch::default());
        let (sink, jobs) = scheduled(&levels);
        let (capture, input) = metered_capture(levels.capture_sink(|_| {}), sink.clone());
        let first = begin_level(&capture, "first");
        let feed = || {
            input.feed_samples(&capture, &[0.5; 960]);
            capture.advance_time(LEVEL_INTERVAL);
        };
        let mut now = Instant::now();
        let mut emitted = Vec::new();
        let mut dispatch = || {
            let mut callback = None;
            jobs.try_recv().unwrap().deliver(
                &capture,
                (now, level_clock_ms()),
                |level| {
                    emitted.push((level.intent_id, level.sequence));
                    Ok(())
                },
                |done| {
                    callback = Some(done);
                    Ok(())
                },
            );
            now += LEVEL_INTERVAL;
            callback.unwrap()
        };
        feed();
        feed();
        let first_done = dispatch();
        for _ in 0..100 {
            feed();
        }
        capture
            .cancel(CancelCapture {
                owner: owner("overlay"),
                intent_id: first.intent_id.clone(),
                session_id: Some(first.session_id.clone()),
                reason: "cancelled",
            })
            .unwrap();
        capture.snapshot().unwrap();
        assert!(!sink(first));
        begin(&capture, owner("overlay"), "second");
        feed();
        assert!(jobs.try_recv().is_err());
        first_done("0".into());
        assert!(jobs.try_recv().is_err());
        feed();
        let second_done = dispatch();
        drop(first_done);
        feed();
        assert!(jobs.try_recv().is_err());
        drop(second_done);
        assert!(jobs.try_recv().is_err());
        feed();
        drop(dispatch());
        assert_eq!(
            emitted,
            [
                ("first".into(), 2),
                ("second".into(), 2),
                ("second".into(), 4)
            ]
        );
        capture.shutdown();
    }

    #[test]
    fn failed_emit_and_eval_release_only_their_own_attempt() {
        let levels = Arc::new(LevelDispatch::default());
        let (sink, jobs) = scheduled(&levels);
        let (capture, _) = metered_capture(levels.capture_sink(|_| {}), sink.clone());
        let mut level = begin_level(&capture, "live");
        let mut emitted = Vec::new();
        let mut failed = None;
        let mut held = None;
        let mut now = Instant::now();
        for sequence in 1..=4 {
            level.sequence = sequence;
            assert!(sink(level.clone()));
            jobs.try_recv().unwrap().deliver(
                &capture,
                (now, 1000),
                |level| {
                    if sequence == 1 {
                        return Err(tauri::Error::WindowNotFound);
                    }
                    emitted.push(level.sequence);
                    Ok(())
                },
                |done| match sequence {
                    1 => panic!("failed emit must skip evaluation"),
                    2 => {
                        failed = Some(done);
                        Err(tauri::Error::WindowNotFound)
                    }
                    _ => {
                        held = Some(done);
                        Ok(())
                    }
                },
            );
            if sequence == 3 {
                failed.take().unwrap()("0".into());
                assert!(sink(level.clone()));
                assert!(jobs.try_recv().is_err());
                held.take().unwrap()("0".into());
            }
            now += LEVEL_INTERVAL;
        }
        assert_eq!(emitted, [2, 3, 4]);
        capture.shutdown();
    }

    #[test]
    fn dispatch_rechecks_capture_gate_age_and_rate_before_emitting() {
        let levels = Arc::new(LevelDispatch::default());
        let (sink, jobs) = scheduled(&levels);
        let (stopping, stopped) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let events = levels.capture_sink(|_| {});
        let probe = sink.clone();
        let (capture, input) = metered_capture(
            Arc::new(move |event| {
                if event.phase == CapturePhase::Stopping {
                    stopping.send(()).unwrap();
                    let pending = wait
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    events(event);
                    assert!(!probe(pending), "Stopping must retire before Idle");
                    return;
                }
                events(event);
            }),
            sink.clone(),
        );
        let mut level = begin_level(&capture, "live");
        let mut emitted = Vec::new();
        let now = Instant::now();
        let mut dispatch = |offset, wall| {
            jobs.try_recv().unwrap().deliver(
                &capture,
                (now + std::time::Duration::from_millis(offset), wall),
                |level| {
                    emitted.push(level.sequence);
                    Ok(())
                },
                |_| Ok(()),
            );
        };
        assert!(!sink(AudioLevel {
            session_id: "other".into(),
            ..level.clone()
        }));
        assert!(sink(AudioLevel {
            generation: level.generation + 1,
            ..level.clone()
        }));
        dispatch(0, 1000);
        for (sequence, offset, wall) in
            [(2, 40, 1151), (3, 80, 999), (4, 120, 1150), (5, 159, 1150)]
        {
            level.sequence = sequence;
            assert!(sink(level.clone()));
            dispatch(offset, wall);
        }

        // Pause between the real gate entering Stopping and the sink retiring the slot.
        input.feed(&capture, 0.5, 500);
        level.sequence = 6;
        assert!(sink(level.clone()));
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                capture.stop(StopCapture {
                    owner: owner("overlay"),
                    intent_id: level.intent_id.clone(),
                    session_id: level.session_id.clone(),
                })
            });
            stopped
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            dispatch(200, 1000);
            resume.send(level.clone()).unwrap();
            stop.join().unwrap().unwrap();
        });
        assert!(!sink(level));
        assert_eq!(emitted, [4]);
        capture.shutdown();
    }
}

#[test]
fn recording_levels_recover_when_the_webview_discards_its_callback() {
    use crate::audio::tests::fixtures::{begin, metered_capture, owner};
    use tauri::Listener;

    let app = app(CountingStore::default());
    let (tx, events) = std::sync::mpsc::channel();
    let _windows = ["dashboard", "overlay"].map(|label| {
        let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
            .build()
            .unwrap();
        let tx = tx.clone();
        window.listen("echo-audio-level", move |event| {
            let payload: serde_json::Value = serde_json::from_str(event.payload()).unwrap();
            tx.send((label, payload)).unwrap();
        });
        window
    });

    let levels = Arc::new(LevelDispatch::default());
    let (tx, jobs) = std::sync::mpsc::channel();
    let (capture, input) = metered_capture(
        levels.capture_sink(|_| {}),
        levels.level_sink(move |job| tx.send(job).unwrap()),
    );
    app.manage(capture.clone());
    let session = begin(&capture, owner("overlay"), "live");
    let mut now = Instant::now();
    for sequence in 1..=2 {
        input.feed_samples(&capture, &[0.5; 960]);
        // MockRuntime accepts the script but drops its callback without invoking it.
        for job in jobs.try_iter() {
            job.dispatch(app.handle(), || (now, level_clock_ms()));
        }
        let received: Vec<_> = events.try_iter().collect();
        assert_eq!(
            received.len(),
            1,
            "level {sequence} should reach the overlay"
        );
        let (target, payload) = &received[0];
        assert_eq!(*target, "overlay");
        assert_eq!(payload["sessionId"], session.session_id);
        assert_eq!(payload["sequence"], sequence);
        assert!(payload["level"].as_f64().unwrap() > 0.5);
        now += LEVEL_INTERVAL;
        capture.advance_time(LEVEL_INTERVAL);
    }
    capture.shutdown();
}
