use super::test_support::{cleanup, initialized, test_database, transcript};
use super::usage_tests::{insert_usage, usage, usage_tables, DROP_USAGE, NO_USAGE, USAGE_TABLES};
use super::*;

// Keep: opening current storage must not follow redirected live artifacts.
#[cfg(unix)]
#[test]
fn storage_open_refuses_symlinked_directory_database_and_sidecars() {
    use std::os::unix::fs::symlink;
    for leaf in [
        "directory",
        "echo.sqlite3",
        "echo.sqlite3-wal",
        "echo.sqlite3-shm",
        "echo.sqlite3-journal",
    ] {
        for dangling in [false, true] {
            let path = test_database("redirected-storage");
            let root = path.parent().unwrap();
            std::fs::create_dir_all(root).unwrap();
            let target = root.join("target");
            if !dangling {
                if leaf == "directory" {
                    std::fs::create_dir(&target).unwrap();
                } else {
                    std::fs::write(&target, b"").unwrap();
                }
            }
            let database = if leaf == "directory" {
                symlink(&target, root.join("current")).unwrap();
                root.join("current/echo.sqlite3")
            } else {
                symlink(&target, root.join(leaf)).unwrap();
                path.clone()
            };
            assert!(
                EchoStorage::open(database).is_err(),
                "followed {leaf}, dangling={dangling}"
            );
            if !dangling && leaf != "directory" {
                assert!(std::fs::read(&target).unwrap().is_empty());
            }
            cleanup(&path);
        }
    }
}

// Keep: scan real database and WAL bytes while the production connection is open.
#[test]
fn secure_deletion_overwrites_pages_and_truncates_wal_for_every_purge_path() {
    for action in [
        "clear",
        "delete",
        "startup",
        "list",
        "settings",
        "empty-clear",
    ] {
        let path = test_database(action);
        let storage = initialized(&path);
        let marker = format!("private-transcript-{action}-marker");
        let mut old = transcript("expired", "2000-01-01T00:00:00Z");
        old.text = marker.repeat(500);
        storage.append_transcript(old).unwrap();
        let retained = transcript("retained", "9998-01-01T00:00:00Z");
        if !matches!(action, "clear" | "delete" | "empty-clear") {
            storage.append_transcript(retained.clone()).unwrap();
        }
        // Put private text in database pages as well as WAL frames.
        storage
            .lock()
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(FULL)")
            .unwrap();
        assert!(std::fs::read(&path)
            .unwrap()
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()));
        match action {
            "clear" => {
                storage.clear_history(1).unwrap();
            }
            "delete" => {
                storage.delete_transcript("expired", 1).unwrap();
            }
            "empty-clear" => {
                storage.delete_transcript("expired", 1).unwrap();
                let result = storage.clear_history(2).unwrap();
                assert_eq!(result.history_revision, 2);
                assert_eq!(result.affected_count, 0);
            }
            "startup" => {
                storage.initialize().unwrap();
            }
            "list" => {
                storage.list_history(10, None).unwrap();
            }
            "settings" => {
                let result = storage
                    .update_settings(
                        0,
                        SettingsPatch {
                            history_retention_days: PatchValue::Value(Some(7)),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                assert_eq!(result.current.revision, 1);
            }
            _ => unreachable!(),
        }
        for suffix in ["", "-wal"] {
            let bytes = std::fs::read(format!("{}{suffix}", path.display())).unwrap();
            assert!(
                !bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
                "{action}: {suffix}"
            );
            if suffix == "-wal" {
                assert!(bytes.is_empty(), "{action}: WAL not truncated");
            }
        }
        if matches!(action, "startup" | "list" | "settings") {
            assert_eq!(
                storage.get_transcript("retained").unwrap().unwrap().record,
                retained
            );
            assert_eq!(storage.list_history(10, None).unwrap().revision, 3);
        }
        drop(storage);
        cleanup(&path);
    }
}

#[test]
fn secure_delete_is_enabled_before_initialization_on_new_and_existing_databases() {
    let path = test_database("secure-open");
    for _ in 0..2 {
        let storage = EchoStorage::open(&path).unwrap();
        let enabled: u32 = storage
            .lock()
            .unwrap()
            .pragma_query_value(None, "secure_delete", |r| r.get(0))
            .unwrap();
        assert_eq!(enabled, 1);
        storage.initialize().unwrap();
    }
    cleanup(&path);
}

// Keep: SQLite itself rejects or ignores the setting, rather than a mocked open.
#[test]
fn secure_delete_failure_blocks_initialization_even_when_sqlite_silently_ignores_it() {
    use rusqlite::ffi;
    use std::ffi::{c_char, c_int, c_void, CStr};
    unsafe extern "C" fn intercept(
        data: *mut c_void,
        action: c_int,
        name: *const c_char,
        value: *const c_char,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        if action == ffi::SQLITE_PRAGMA && !name.is_null() && !value.is_null() {
            // SAFETY: SQLite provides NUL-terminated pragma names valid during the callback.
            if unsafe { CStr::from_ptr(name) }.to_bytes() == b"secure_delete" {
                // SAFETY: the test keeps this c_int alive until the authorizer is removed.
                return unsafe { *data.cast::<c_int>() };
            }
        }
        ffi::SQLITE_OK
    }
    for mut mode in [ffi::SQLITE_DENY, ffi::SQLITE_IGNORE] {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .pragma_update(None, "secure_delete", "OFF")
            .unwrap();
        // SAFETY: the connection is live and used synchronously on this thread.
        // mode outlives all callbacks and is detached before leaving the iteration.
        let result = unsafe {
            ffi::sqlite3_set_authorizer(
                connection.handle(),
                Some(intercept),
                (&mut mode as *mut c_int).cast(),
            )
        };
        assert_eq!(result, ffi::SQLITE_OK);
        let result = database::enable_secure_delete(&connection);
        // SAFETY: removing the authorizer from the same live connection ends its borrow of mode.
        unsafe {
            ffi::sqlite3_set_authorizer(connection.handle(), None, std::ptr::null_mut());
        }
        assert_eq!(result, Err(StorageError::Database));
    }
}

// Keep: a real second reader blocks TRUNCATE after commit, then the next purge retries.
#[test]
fn checkpoint_busy_returns_committed_state_and_retries_without_revision_changes() {
    for action in ["clear", "delete", "settings", "list", "startup"] {
        let path = test_database("checkpoint-busy");
        let storage = initialized(&path);
        storage
            .lock()
            .unwrap()
            .busy_timeout(std::time::Duration::from_millis(1))
            .unwrap();
        storage
            .append_transcript(transcript("expired", "2000-01-01T00:00:00Z"))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM transcripts;")
            .unwrap();
        let result = match action {
            "clear" => serde_json::to_value(storage.clear_history(1).unwrap()).unwrap(),
            "delete" => {
                serde_json::to_value(storage.delete_transcript("expired", 1).unwrap()).unwrap()
            }
            "settings" => serde_json::to_value(
                storage
                    .update_settings(
                        0,
                        SettingsPatch {
                            history_retention_days: PatchValue::Value(Some(7)),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
            )
            .unwrap(),
            "list" => serde_json::to_value(storage.list_history(10, None).unwrap()).unwrap(),
            "startup" => serde_json::json!({"cleanupStatus": storage.initialize().unwrap()}),
            _ => unreachable!(),
        };
        assert_eq!(result["cleanupStatus"], "pending", "{action}");
        assert!(storage.get_transcript("expired").unwrap().is_none());
        let empty = storage.clear_history(2).unwrap();
        assert_eq!(empty.affected_count, 0);
        assert_eq!(empty.history_revision, 2);
        assert_eq!(
            serde_json::to_value(empty).unwrap()["cleanupStatus"],
            "pending"
        );
        reader.execute_batch("COMMIT").unwrap();
        let page = storage.list_history(10, None).unwrap();
        assert_eq!(page.revision, 2);
        assert_eq!(
            serde_json::to_value(page).unwrap()["cleanupStatus"],
            "complete"
        );
        assert_eq!(
            std::fs::metadata(format!("{}-wal", path.display()))
                .unwrap()
                .len(),
            0
        );
        drop(reader);
        drop(storage);
        cleanup(&path);
    }
}

// Keep: each Background combination commits one field at a time, reports only real changes and survives reopening.
#[test]
fn settings_persist_across_restart_and_reject_stale_windows() {
    for (run_in_background, launch_at_login) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let path = test_database("settings");
        let expected = {
            let storage = initialized(&path);
            let initial = storage.read_settings().unwrap();
            assert_eq!(initial.revision, 0);
            assert!(!initial.settings.run_in_background);
            assert!(!initial.settings.launch_at_login);
            let update = storage
                .update_settings(
                    0,
                    SettingsPatch {
                        debug_logging_enabled: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(update.current.revision, 1);
            assert!(update.current.settings.debug_logging_enabled);
            assert_eq!(
                storage
                    .update_settings(0, SettingsPatch::default())
                    .unwrap_err(),
                StorageError::RevisionConflict {
                    resource: "settings",
                    expected: 0,
                    actual: 1
                }
            );
            let mut current = update.current;
            for (field, value) in [
                (SettingsField::RunInBackground, run_in_background),
                (SettingsField::LaunchAtLogin, launch_at_login),
            ] {
                current = commit_background(&storage, current, field, value);
            }
            current
        };
        let reopened = initialized(&path);
        let mut current = reopened.read_settings().unwrap();
        assert_eq!(current, expected);
        assert_eq!(
            (
                current.settings.run_in_background,
                current.settings.launch_at_login
            ),
            (run_in_background, launch_at_login)
        );
        assert!(current.settings.debug_logging_enabled);
        for field in [SettingsField::RunInBackground, SettingsField::LaunchAtLogin] {
            current = commit_background(&reopened, current, field, false);
        }
        drop(reopened);
        cleanup(&path);
    }
}

/// Commits a one-field Background patch, as the dashboard does, and checks that
/// only that field changed and that changedFields names it only when it changed.
fn commit_background(
    storage: &EchoStorage,
    current: SettingsEnvelope,
    field: SettingsField,
    value: bool,
) -> SettingsEnvelope {
    let mut patch = SettingsPatch::default();
    let mut expected = current.settings.clone();
    let previous = match field {
        SettingsField::RunInBackground => {
            patch.run_in_background = Some(value);
            std::mem::replace(&mut expected.run_in_background, value)
        }
        SettingsField::LaunchAtLogin => {
            patch.launch_at_login = Some(value);
            std::mem::replace(&mut expected.launch_at_login, value)
        }
        _ => unreachable!(),
    };
    let update = storage.update_settings(current.revision, patch).unwrap();
    assert_eq!(update.current.revision, current.revision + 1);
    assert_eq!(update.current.settings, expected);
    let changed = if previous == value {
        vec![]
    } else {
        vec![field]
    };
    assert_eq!(update.changed_fields, changed);
    update.current
}

#[test]
fn history_actions_use_collection_and_record_revisions() {
    let path = test_database("history-crud");
    let storage = initialized(&path);
    let first = storage
        .append_transcript(transcript("first", "9998-09-09T10:00:00Z"))
        .unwrap();
    assert_eq!(first.history_revision, 1);
    let second = storage
        .append_transcript(transcript("second", "9998-09-09T11:00:00Z"))
        .unwrap();
    assert_eq!(second.history_revision, 2);
    let page = storage.list_history(10, None).unwrap();
    assert_eq!(page.total_count, 2);
    assert_eq!(
        page.records
            .iter()
            .map(|value| value.record.id.as_str())
            .collect::<Vec<_>>(),
        ["second", "first"]
    );

    let delivered = storage
        .update_transcript_delivery("first", 1, "pasted", None)
        .unwrap();
    let delivered = delivered.transcript.unwrap();
    assert_eq!(delivered.revision, 2);
    assert_eq!(delivered.record.text, "hello");
    assert_eq!(
        storage
            .update_transcript_delivery("first", 2, "failed", Some("provider_failed"))
            .unwrap_err(),
        StorageError::Validation("transcript.delivery")
    );
    assert!(matches!(
        storage.delete_transcript("first", 1),
        Err(StorageError::RevisionConflict { .. })
    ));
    let deletion = storage.delete_transcript("first", 2).unwrap();
    assert_eq!(deletion.record_id.as_deref(), Some("first"));
    assert_eq!(deletion.affected_count, 1);
    assert!(matches!(
        storage.clear_history(2),
        Err(StorageError::RevisionConflict { .. })
    ));
    let current = storage.list_history(10, None).unwrap().revision;
    storage.clear_history(current).unwrap();
    assert!(storage.list_history(10, None).unwrap().records.is_empty());
    cleanup(&path);
}

#[test]
fn identical_append_is_idempotent_and_different_duplicate_conflicts() {
    let path = test_database("idempotency");
    let storage = initialized(&path);
    let record = transcript("same", "2026-09-09T10:00:00Z");
    storage.append_transcript(record.clone()).unwrap();
    let repeated = storage.append_transcript(record.clone()).unwrap();
    assert_eq!(repeated.history_revision, 1);
    let mut conflicting = record;
    conflicting.text = "different".into();
    assert_eq!(
        storage.append_transcript(conflicting).unwrap_err(),
        StorageError::TranscriptConflict
    );
    cleanup(&path);
}

#[test]
fn retention_purges_only_expired_records_and_increments_once() {
    let path = test_database("retention");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("old", "2000-01-01T00:00:00Z"))
        .unwrap();
    storage
        .append_transcript(transcript("new", "9998-09-08T00:00:00Z"))
        .unwrap();
    let preview = storage.preview_retention(Some(3650)).unwrap();
    assert_eq!((preview.delete_count, preview.retain_count), (1, 1));
    let revision = storage
        .purge_history(Some(30), "2026-09-09T00:00:00Z")
        .unwrap();
    assert_eq!(revision, 3);
    let records = storage.list_history(10, None).unwrap().records;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].record.id, "new");
    cleanup(&path);
}

#[test]
fn startup_applies_persisted_retention_before_the_first_read() {
    let path = test_database("startup-retention");
    {
        let storage = initialized(&path);
        storage
            .append_transcript(transcript("old", "2000-01-01T00:00:00Z"))
            .unwrap();
        storage
            .append_transcript(transcript("new", "9998-01-01T00:00:00Z"))
            .unwrap();
        insert_stage(&storage, "old");
        insert_stage(&storage, "new");
    }
    let reopened = initialized(&path);
    assert_eq!(stage_count(&reopened), 1);
    let page = reopened.list_history(10, None).unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].record.id, "new");
    reopened.clear_history(page.revision).unwrap();
    assert_eq!(stage_count(&reopened), 0);
    drop(reopened);
    cleanup(&path);
}

#[test]
fn validation_rejects_secrets_unknown_providers_and_oversized_audio() {
    let secret_settings = serde_json::json!({
        "pushToTalkShortcut":"Fn","providerId":"groq-whisper-turbo",
        "providerApiKeys":{"groq-whisper-turbo":"secret"}
    });
    assert!(serde_json::from_value::<PersistedSettings>(secret_settings).is_err());
    let mut settings = PersistedSettings {
        provider_id: "unknown".into(),
        ..Default::default()
    };
    assert_eq!(
        settings.validate().unwrap_err(),
        StorageError::Validation("providerId")
    );
    let mut record = transcript("large", "2026-09-09T10:00:00Z");
    record.audio.byte_size = MAX_AUDIO_BYTES + 1;
    assert_eq!(
        record.validate().unwrap_err(),
        StorageError::Validation("transcript.audio.byteSize")
    );
}

#[test]
fn settings_patch_distinguishes_missing_null_and_empty_optional_values() {
    let patch: SettingsPatch = serde_json::from_value(serde_json::json!({
        "language": null,
        "customPrompt": "   ",
        "fallbackShortcut": "",
        "historyRetentionDays": null
    }))
    .unwrap();
    let initial = PersistedSettings {
        language_mode: LanguageMode::Fixed,
        language: Some("en".into()),
        custom_prompt: Some("prompt".into()),
        fallback_shortcut: Some("shortcut".into()),
        ..Default::default()
    };
    let (settings, changed) = initial.patched(patch).unwrap();
    assert_eq!(settings.language, None);
    assert_eq!(settings.custom_prompt, None);
    assert_eq!(settings.fallback_shortcut, None);
    assert_eq!(settings.history_retention_days, None);
    assert!(changed.contains(&SettingsField::Language));
    let missing: SettingsPatch = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(missing.language.is_missing());
}

#[cfg(unix)]
#[test]
fn database_directory_and_file_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let path = test_database("permissions");
    let storage = initialized(&path);
    assert_eq!(
        std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(storage);
    cleanup(&path);
}

#[test]
fn initialization_rejects_unknown_schema_versions() {
    let path = test_database("future-schema");
    let storage = initialized(&path);
    drop(storage);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE schema_meta SET value='2' WHERE key='schema_version'",
            [],
        )
        .unwrap();
    connection.execute_batch(DROP_USAGE).unwrap();
    let reopened = EchoStorage::open(&path).unwrap();
    assert_eq!(
        reopened.initialize().unwrap_err(),
        StorageError::Validation("schemaVersion")
    );
    assert!(usage_tables(&connection).is_empty());
    drop(connection);
    cleanup(&path);
}

// Keep: real saved rows tolerate only the retired fields, without read-time rewrites.
#[test]
fn retired_settings_rows_load_save_and_reopen_without_resetting_live_values() {
    for retired in [
        serde_json::json!({}),
        serde_json::json!({"turboModeEnabled": true}),
        serde_json::json!({"providerEnvVarNames": {"groq-whisper-turbo": "GROQ_API_KEY"}}),
        serde_json::json!({"turboModeEnabled": [null, {}], "providerEnvVarNames": 42}),
        serde_json::json!({"turboModeEnabled": null, "providerEnvVarNames": [false]}),
    ] {
        let path = test_database("retired-settings");
        let storage = initialized(&path);
        let expected = PersistedSettings {
            provider_id: "deepgram-nova-3".into(),
            push_to_talk_shortcut: "Alt+Space".into(),
            phrasebook_terms: vec!["Echo".into()],
            language_mode: LanguageMode::Fixed,
            language: Some("es".into()),
            custom_prompt: Some("Saved instruction".into()),
            restore_clipboard: false,
            ..Default::default()
        };
        let mut old = crate::storage::test_support::legacy_settings(&expected);
        old.as_object_mut().unwrap().remove("turboModeEnabled");
        old.as_object_mut().unwrap().remove("providerEnvVarNames");
        // A 0.3.2 row predates the Background settings, which must read as off.
        old.as_object_mut().unwrap().remove("runInBackground");
        old.as_object_mut().unwrap().remove("launchAtLogin");
        old.as_object_mut()
            .unwrap()
            .extend(retired.as_object().unwrap().clone());
        let original = old.to_string();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE settings SET revision=7,value_json=?1 WHERE id=1",
                [&original],
            )
            .unwrap();
        drop(storage);
        let storage = initialized(&path);
        let loaded = storage.read_settings().unwrap();
        let mut normalized = expected;
        normalized.validate().unwrap();
        assert_eq!(loaded.revision, 7);
        assert_eq!(loaded.settings, normalized);
        let stored: String = connection
            .query_row("SELECT value_json FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, original);
        let saved = storage
            .update_settings(
                7,
                SettingsPatch {
                    debug_logging_enabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(saved.current.revision, 8);
        assert!(saved.current.settings.debug_logging_enabled);
        assert_eq!(saved.changed_fields, [SettingsField::DebugLoggingEnabled]);
        let stored: String = connection
            .query_row("SELECT value_json FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert!(json.get("turboModeEnabled").is_none());
        assert!(json.get("providerEnvVarNames").is_none());
        let version: u32 = connection
            .query_row(
                "SELECT schema_version FROM settings WHERE id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, 1);
        drop(storage);
        let reopened = initialized(&path);
        assert_eq!(reopened.read_settings().unwrap(), saved.current);
        drop(reopened);
        drop(connection);
        cleanup(&path);
    }
}

// Keep: rows written before the re-copy switch existed read it as on, and the switch commits alone.
#[test]
fn recopy_on_double_tap_reads_on_for_older_rows_and_commits_alone() {
    let path = test_database("recopy-setting");
    let storage = initialized(&path);
    let mut old = test_support::legacy_settings(&PersistedSettings {
        recopy_on_double_tap: false,
        ..Default::default()
    });
    old.as_object_mut().unwrap().remove("recopyOnDoubleTap");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE settings SET revision=3,value_json=?1 WHERE id=1",
            [old.to_string()],
        )
        .unwrap();
    assert!(
        storage
            .read_settings()
            .unwrap()
            .settings
            .recopy_on_double_tap
    );
    let update = storage
        .update_settings(
            3,
            SettingsPatch {
                recopy_on_double_tap: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!update.current.settings.recopy_on_double_tap);
    assert_eq!(update.changed_fields, [SettingsField::RecopyOnDoubleTap]);
    drop(storage);
    let reopened = initialized(&path);
    assert_eq!(reopened.read_settings().unwrap(), update.current);
    drop(reopened);
    drop(connection);
    cleanup(&path);
}

// Keep: compatibility filtering must preserve storage and command trust boundaries.
#[test]
fn retired_settings_filter_keeps_live_validation_and_patch_rejection_strict() {
    let path = test_database("strict-settings");
    let storage = initialized(&path);
    let connection = rusqlite::Connection::open(&path).unwrap();
    for invalid in [
        serde_json::json!({"unrelatedUnknown": true}),
        serde_json::json!({"providerApiKeys": {}}),
        serde_json::json!({"providerId": "unknown"}),
        serde_json::json!({"pushToTalkShortcut": ""}),
        serde_json::json!({"providerKeySaved": {"unknown": true}}),
        serde_json::json!({"providerKeySaved": {"elevenlabs-scribe-v3": true}}),
        serde_json::json!({"providerKeySaved": {"xai-stt": "true"}}),
        serde_json::json!({"providerKeyStatuses": {"unknown": "valid"}}),
        serde_json::json!({"providerKeyStatuses": {"elevenlabs-scribe-v3": "valid"}}),
        serde_json::json!({"providerKeyStatuses": {"xai-stt": "unknown"}}),
        serde_json::json!({"runInBackground": "true"}),
        serde_json::json!({"runInBackground": null}),
        serde_json::json!({"launchAtLogin": 1}),
        serde_json::json!({"launchAtLogin": null}),
        serde_json::json!({"recopyOnDoubleTap": "true"}),
        serde_json::json!({"recopyOnDoubleTap": null}),
    ] {
        let mut row = crate::storage::test_support::legacy_settings(&PersistedSettings::default());
        row["turboModeEnabled"] = serde_json::json!(false);
        row["providerEnvVarNames"] = serde_json::json!({});
        row.as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        connection
            .execute(
                "UPDATE settings SET value_json=?1 WHERE id=1",
                [row.to_string()],
            )
            .unwrap();
        assert!(storage.read_settings().is_err());
    }
    for patch in [
        serde_json::json!({"turboModeEnabled": false}),
        serde_json::json!({"providerEnvVarNames": {}}),
        serde_json::json!({"turboModeEnabled": null, "providerEnvVarNames": null}),
        serde_json::json!({"runInBackground": "true"}),
        serde_json::json!({"launchAtLogin": 1}),
        serde_json::json!({"recopyOnDoubleTap": 1}),
    ] {
        assert!(serde_json::from_value::<SettingsPatch>(patch).is_err());
    }
    // As for the other booleans, a null patch value means the field is omitted.
    assert_eq!(
        serde_json::from_value::<SettingsPatch>(
            serde_json::json!({"runInBackground": null, "launchAtLogin": null})
        )
        .unwrap(),
        SettingsPatch::default()
    );
    drop(connection);
    drop(storage);
    cleanup(&path);
}

#[test]
fn legacy_webm_mime_and_calendar_validity_match_installed_data() {
    let mut legacy = transcript("legacy", "2026-09-09T10:00:00.123-05:00");
    legacy.audio.mime_type = "audio/webm; codecs=opus".into();
    legacy.validate().unwrap();
    assert_eq!(legacy.audio.mime_type, "audio/webm; codecs=opus");
    for mime in ["audio/ogg;codecs=opus", "audio/mp4; codecs=mp4a.40.2"] {
        legacy.audio.mime_type = mime.into();
        legacy.validate().unwrap();
    }
    let mut invalid = transcript("invalid-date", "2026-02-31T10:00:00Z");
    assert_eq!(
        invalid.validate().unwrap_err(),
        StorageError::Validation("transcript.createdAt")
    );
    for created_at in ["2026-09-09T10:00:60Z", "2026-09-09T10:00:00Zé"] {
        let mut invalid = transcript("invalid-time", created_at);
        assert_eq!(
            invalid.validate().unwrap_err(),
            StorageError::Validation("transcript.createdAt")
        );
    }
}

// Keep: schema v1 receipts remain opaque through initialization and native writes.
#[test]
fn initialization_and_native_writes_preserve_every_legacy_receipt_column() {
    let path = test_database("inert-receipts");
    let storage = initialized(&path);
    let rows = [
        (
            "complete",
            "complete",
            "old-checksum",
            "{ \"status\": \"complete\" }",
            "original",
        ),
        (
            "incomplete",
            "state_imported",
            "unfinished",
            "{}",
            "earlier",
        ),
        (
            "malformed",
            "unknown",
            "invalid",
            "{broken",
            "not-a-timestamp",
        ),
    ];
    for row in rows {
        storage
            .lock()
            .unwrap()
            .execute("INSERT INTO legacy_migrations VALUES(?1,?2,?3,?4,?5)", row)
            .unwrap();
    }
    let settings = storage
        .update_settings(
            0,
            SettingsPatch {
                custom_prompt: PatchValue::Value(Some("native settings".into())),
                ..Default::default()
            },
        )
        .unwrap()
        .current;
    let record = storage
        .append_transcript(transcript("retained", "9998-09-09T10:00:00Z"))
        .unwrap()
        .transcript;
    drop(storage);
    let reopened = initialized(&path);
    assert_eq!(reopened.read_settings().unwrap(), settings);
    assert_eq!(reopened.get_transcript("retained").unwrap(), record);
    let connection = reopened.lock().unwrap();
    let version: String = connection
        .query_row(
            "SELECT value FROM schema_meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, "1");
    let actual: Vec<(String, String, String, String, String)> = connection
        .prepare("SELECT migration_id,status,source_checksum,receipt_json,updated_at FROM legacy_migrations ORDER BY migration_id")
        .unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
        .unwrap().collect::<Result<_, _>>().unwrap();
    let expected: Vec<_> = rows
        .into_iter()
        .map(|(id, status, checksum, receipt, updated)| {
            (
                id.to_owned(),
                status.to_owned(),
                checksum.to_owned(),
                receipt.to_owned(),
                updated.to_owned(),
            )
        })
        .collect();
    assert_eq!(actual, expected);
    drop(connection);
    drop(reopened);
    cleanup(&path);
}

// Keep: ordinary history reads leave live WAL frames alone when no cleanup is owed.
#[test]
fn history_pages_without_purges_preserve_wal() {
    let path = test_database("list-no-purge");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("retained", "9998-01-01T00:00:00Z"))
        .unwrap();
    let wal = format!("{}-wal", path.display());
    let before = std::fs::read(&wal).unwrap();
    assert!(!before.is_empty());
    for _ in 0..2 {
        let page = storage.list_history(10, None).unwrap();
        assert!(!page.purged);
        assert_eq!(page.cleanup_status, CleanupStatus::Complete);
        assert_eq!(page.records.len(), 1);
        assert!(
            std::fs::read(&wal).unwrap() == before,
            "history read changed the WAL"
        );
    }
    drop(storage);
    cleanup(&path);
}

// Keep: real legacy rows infer presence once; explicit metadata survives status changes and restart.
#[test]
fn credentials_saved_marker_upgrades_legacy_rows_and_preserves_explicit_false() {
    use crate::providers::{retired, ProviderId};
    let accounts = || ProviderId::accounts().chain(retired::ACCOUNTS);
    for mode in ["literal", "env"] {
        for status in [None, Some("valid"), Some("unchecked"), Some("invalid")] {
            let path = test_database("saved-marker");
            let storage = initialized(&path);
            let connection = rusqlite::Connection::open(&path).unwrap();
            let mut row =
                crate::storage::test_support::legacy_settings(&PersistedSettings::default());
            row.as_object_mut().unwrap().remove("providerKeySaved");
            row["providerCredentialModes"] = serde_json::json!({});
            for account in accounts() {
                row["providerCredentialModes"][account] = serde_json::json!(mode);
                if let Some(status) = status {
                    row["providerKeyStatuses"][account] = serde_json::json!(status);
                }
            }
            let original = row.to_string();
            connection
                .execute("UPDATE settings SET revision=7,value_json=?1", [&original])
                .unwrap();
            let loaded = storage.read_settings().unwrap();
            let json = serde_json::to_value(&loaded.settings).unwrap();
            let saved = mode == "literal" && status.is_some();
            for account in ProviderId::accounts() {
                assert_eq!(json["providerKeySaved"][account], saved);
            }
            // A removed model keeps its marker only while a key may need deleting.
            for account in retired::ACCOUNTS {
                let marker = json["providerKeySaved"].get(account);
                assert_eq!(marker, saved.then_some(&serde_json::json!(true)));
                assert!(json["providerKeyStatuses"].get(account).is_none());
            }
            assert_eq!(loaded.revision, 7);
            let raw: String = connection
                .query_row("SELECT value_json FROM settings", [], |r| r.get(0))
                .unwrap();
            assert_eq!(raw, original, "read must not rewrite the legacy row");
            let saved = storage
                .update_settings(
                    7,
                    SettingsPatch {
                        debug_logging_enabled: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap();
            let mut explicit =
                crate::storage::test_support::legacy_settings(&saved.current.settings);
            // Explicit false wins over the literal mode, for removed models too.
            explicit["providerCredentialModes"] = row["providerCredentialModes"].clone();
            explicit["providerKeyStatuses"] = row["providerKeyStatuses"].clone();
            for account in accounts() {
                explicit["providerKeySaved"][account] = false.into();
            }
            connection
                .execute("UPDATE settings SET value_json=?1", [explicit.to_string()])
                .unwrap();
            drop(storage);
            let reopened = initialized(&path);
            let json = serde_json::to_value(reopened.read_settings().unwrap().settings).unwrap();
            let expected: serde_json::Map<_, _> = ProviderId::accounts()
                .map(|account| (account.into(), false.into()))
                .collect();
            assert_eq!(json["providerKeySaved"], serde_json::json!(expected));
            drop(reopened);
            drop(connection);
            cleanup(&path);
        }
    }
    assert!(serde_json::from_value::<SettingsPatch>(
        serde_json::json!({"providerKeySaved": {"groq-whisper-turbo": true}})
    )
    .is_err());
}

// Keep: the owner's revision-11 row and malformed retired data survive without a read-time write.
#[test]
fn credentials_retire_modes_after_legacy_inference_and_reject_renderer_modes() {
    for modes in [
        serde_json::json!({"groq-whisper-turbo": "literal", "xai-stt": "env"}),
        serde_json::json!({"unknown": "invalid"}),
        serde_json::json!([null, 42]),
    ] {
        let path = test_database("retire-modes");
        let storage = initialized(&path);
        let connection = rusqlite::Connection::open(&path).unwrap();
        let mut row = crate::storage::test_support::legacy_settings(&PersistedSettings::default());
        row["providerCredentialModes"] = modes;
        row["providerKeySaved"]["groq-whisper-turbo"] = true.into();
        row["providerKeyStatuses"]["groq-whisper-turbo"] = "valid".into();
        let original = row.to_string();
        connection
            .execute("UPDATE settings SET revision=11,value_json=?1", [&original])
            .unwrap();
        let loaded = storage.read_settings().unwrap();
        assert_eq!(loaded.revision, 11);
        assert!(loaded.settings.provider_key_saved["groq-whisper-turbo"]);
        assert_eq!(
            loaded.settings.provider_key_statuses["groq-whisper-turbo"],
            "valid"
        );
        assert!(serde_json::to_value(&loaded.settings)
            .unwrap()
            .get("providerCredentialModes")
            .is_none());
        let raw: String = connection
            .query_row("SELECT value_json FROM settings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw, original);
        let saved = storage
            .update_settings(
                11,
                SettingsPatch {
                    debug_logging_enabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap()
            .current;
        let raw: String = connection
            .query_row("SELECT value_json FROM settings", [], |r| r.get(0))
            .unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&raw)
            .unwrap()
            .get("providerCredentialModes")
            .is_none());
        drop(storage);
        let reopened = initialized(&path);
        assert_eq!(reopened.read_settings().unwrap(), saved);
        drop(reopened);
        drop(connection);
        cleanup(&path);
    }
}

#[test]
fn credentials_renderer_patch_rejects_retired_modes_and_private_fields() {
    for patch in [
        serde_json::json!({"providerCredentialModes": {"groq-whisper-turbo": "literal"}}),
        serde_json::json!({"providerKeySaved": {"groq-whisper-turbo": true}}),
        serde_json::json!({"providerApiKeys": {}}),
        serde_json::json!({"unknown": true}),
    ] {
        assert!(serde_json::from_value::<SettingsPatch>(patch).is_err());
    }
}

// Keep: delivery outcomes retain the provider failure attached to partial speech.
#[test]
fn partial_history_preserves_provider_error_through_delivery() {
    let path = test_database("partial-delivery");
    let storage = initialized(&path);
    let mut row = transcript("partial", "9998-09-09T10:00:00Z");
    row.text = "before [Transcription gap] after".into();
    row.error_code = Some("provider_failed".into());
    storage.append_transcript(row).unwrap();
    for (revision, mode, error) in [(1, "pasted", None), (2, "failed", Some("insertion_failed"))] {
        let updated = storage
            .update_transcript_delivery("partial", revision, mode, error)
            .unwrap()
            .transcript
            .unwrap();
        assert_eq!(
            updated.record.error_code.as_deref(),
            Some("provider_failed")
        );
        assert_eq!(updated.record.insertion_mode, mode);
    }
    drop(storage);
    cleanup(&path);
}

/// The error a login-item closure returns in these tests; storage errors pass through it.
#[derive(Debug, PartialEq)]
enum LoginItemTestError {
    Storage(StorageError),
    Refused(&'static str),
}

impl From<StorageError> for LoginItemTestError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl std::fmt::Display for LoginItemTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

fn launch_at_login_patch(on: bool) -> SettingsPatch {
    SettingsPatch {
        launch_at_login: Some(on),
        ..Default::default()
    }
}

// Keep: a refused registration rolls back the whole transaction, including the
// retention purge staged with it, so the row, its revision and History are unchanged.
#[test]
fn login_item_refusal_rolls_back_the_row_and_its_retention_purge() {
    let path = test_database("login-item-rollback");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("expired", "2000-01-01T00:00:00Z"))
        .unwrap();
    let before = storage.read_settings().unwrap();
    let mut calls = Vec::new();
    let error = storage
        .update_settings_with_login_item(
            0,
            SettingsPatch {
                launch_at_login: Some(true),
                history_retention_days: PatchValue::Value(Some(7)),
                ..Default::default()
            },
            |on| {
                calls.push(on);
                Err(LoginItemTestError::Refused("denied"))
            },
        )
        .unwrap_err();
    assert_eq!(error, LoginItemTestError::Refused("denied"));
    assert_eq!(calls, [true]);
    assert_eq!(storage.read_settings().unwrap(), before);
    assert!(storage.get_transcript("expired").unwrap().is_some());
    drop(storage);
    cleanup(&path);
}

// Keep: a credential commit issued while registration runs waits on the storage lock
// and lands after the login-item save, whichever way registration ends.
#[test]
fn competing_credential_commit_waits_for_login_item_registration() {
    let provider = crate::providers::ProviderId::GroqWhisperTurbo;
    for registration_succeeds in [true, false] {
        let path = test_database("login-item-competing");
        let storage = initialized(&path);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let result =
                storage.update_settings_with_login_item(0, launch_at_login_patch(true), |_| {
                    let sender = sender.clone();
                    let storage = &storage;
                    scope.spawn(move || {
                        let _ =
                            sender.send(storage.set_provider_key_saved(provider.account(), true));
                    });
                    assert!(
                        receiver
                            .recv_timeout(std::time::Duration::from_millis(200))
                            .is_err(),
                        "credential commit landed while registration held the row open"
                    );
                    if registration_succeeds {
                        Ok(())
                    } else {
                        Err(LoginItemTestError::Refused("denied"))
                    }
                });
            assert_eq!(result.is_ok(), registration_succeeds);
        });
        let credential = receiver.recv().unwrap().unwrap().unwrap();
        let expected_revision = if registration_succeeds { 2 } else { 1 };
        assert_eq!(credential.current.revision, expected_revision);
        assert_eq!(
            credential.current.settings.launch_at_login,
            registration_succeeds
        );
        assert!(credential.current.settings.provider_key_saved[provider.as_str()]);
        assert_eq!(storage.read_settings().unwrap(), credential.current);
        drop(storage);
        cleanup(&path);
    }
}

// Keep: when COMMIT fails after registration succeeded, the OS change is undone with
// the previous value; a failed undo still returns the storage error, not the undo's.
#[test]
fn failed_commit_undoes_the_login_item_change() {
    for (start_on, undo_succeeds) in [(false, true), (false, false), (true, true)] {
        let path = test_database("login-item-commit-fails");
        let storage = initialized(&path);
        if start_on {
            storage
                .update_settings_with_login_item(0, launch_at_login_patch(true), |_| {
                    Ok::<(), LoginItemTestError>(())
                })
                .unwrap();
        }
        let before = storage.read_settings().unwrap();
        let mut calls = Vec::new();
        let error = storage
            .update_settings_with_login_item_using(
                before.revision,
                launch_at_login_patch(!start_on),
                |on| {
                    calls.push(on);
                    if calls.len() == 2 && !undo_succeeds {
                        return Err(LoginItemTestError::Refused("undo denied"));
                    }
                    Ok(())
                },
                |transaction| {
                    drop(transaction);
                    Err(rusqlite::Error::ExecuteReturnedResults)
                },
            )
            .unwrap_err();
        assert_eq!(error, LoginItemTestError::Storage(StorageError::Database));
        assert_eq!(calls, [!start_on, start_on]);
        assert_eq!(storage.read_settings().unwrap(), before);
        drop(storage);
        cleanup(&path);
    }
}

// Existing v1 databases gain the sort index, stage and usage tables without losing old rows,
// stage samples, schema version 1, the original index or full CRUD.
#[test]
fn initialize_upgrades_v1_history_idempotently_and_keeps_crud_working() {
    let path = test_database("upgrade-created-instant-index");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 CREATE TABLE settings(
                   id INTEGER PRIMARY KEY CHECK(id=1), schema_version INTEGER NOT NULL,
                   revision INTEGER NOT NULL, value_json TEXT NOT NULL, updated_at TEXT NOT NULL
                 );
                 CREATE TABLE history_meta(
                   id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL
                 );
                 CREATE TABLE transcripts(
                   id TEXT PRIMARY KEY, record_revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                   text TEXT NOT NULL, duration_ms INTEGER NOT NULL CHECK(duration_ms>=0),
                   provider_id TEXT NOT NULL, provider_model TEXT, language TEXT, prompt TEXT,
                   timings_json TEXT NOT NULL, audio_mime_type TEXT NOT NULL,
                   audio_byte_size INTEGER NOT NULL CHECK(audio_byte_size>=0),
                   insertion_mode TEXT NOT NULL, source TEXT NOT NULL, error_code TEXT,
                   updated_at TEXT NOT NULL
                 );
                 CREATE INDEX transcripts_created_at ON transcripts(created_at DESC, id DESC);
                 CREATE TABLE legacy_migrations(
                   migration_id TEXT PRIMARY KEY, status TEXT NOT NULL,
                   source_checksum TEXT NOT NULL, receipt_json TEXT NOT NULL, updated_at TEXT NOT NULL
                 );
                 INSERT INTO schema_meta(key,value) VALUES('schema_version','1');
                 INSERT INTO history_meta(id,revision) VALUES(1,1);
                 INSERT INTO transcripts(
                   id,record_revision,created_at,text,duration_ms,provider_id,provider_model,
                   language,prompt,timings_json,audio_mime_type,audio_byte_size,insertion_mode,
                   source,error_code,updated_at
                 ) VALUES(
                   'pre-upgrade',1,'9998-09-09T05:00:00Z','placeholder-existing',1000,
                   'groq-whisper-turbo',NULL,'en',NULL,
                   '{\"recordingMs\":1000.0,\"blobReadyMs\":0.0,\"uploadMs\":0.0,\"stopToTranscriptMs\":500.0}',
                   'audio/wav',4096,'pasted','desktop',NULL,'9998-09-09T05:00:00Z'
                 );",
            )
            .unwrap();
        let has_instant: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='transcripts_created_instant')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!has_instant);
        assert!(usage_tables(&connection).is_empty());
    }

    let storage = EchoStorage::open(&path).unwrap();
    for _ in 0..2 {
        storage.initialize().unwrap();
        let connection = storage.lock().unwrap();
        for index_name in ["transcripts_created_at", "transcripts_created_instant"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                    [index_name],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "expected index {index_name} to exist");
        }
        assert_eq!(usage_tables(&connection), USAGE_TABLES);
        assert_eq!(usage(&connection, "pre-upgrade"), NO_USAGE);
        let version: String = connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "1");
    }

    let mut added = transcript("post-upgrade", "9998-09-09T06:00:00Z");
    added.text = "placeholder-added".into();
    added.prompt = None;
    let appended = storage.append_transcript(added).unwrap();
    assert_eq!(appended.history_revision, 2);
    assert_eq!(appended.affected_count, 1);
    insert_stage(&storage, "post-upgrade");
    storage.initialize().unwrap();
    assert_eq!(stage_count(&storage), 1);

    let updated = storage
        .update_transcript_delivery("post-upgrade", 1, "copied", None)
        .unwrap();
    let updated_row = updated.transcript.unwrap();
    assert_eq!(updated_row.revision, 2);
    assert_eq!(updated_row.record.insertion_mode, "copied");

    let page = storage.list_history(10, None).unwrap();
    let ids: Vec<_> = page
        .records
        .iter()
        .map(|stored| stored.record.id.as_str())
        .collect();
    assert_eq!(ids, ["post-upgrade", "pre-upgrade"]);

    let deleted = storage.delete_transcript("post-upgrade", 2).unwrap();
    assert_eq!(deleted.record_id.as_deref(), Some("post-upgrade"));
    assert_eq!(deleted.affected_count, 1);
    assert!(storage.get_transcript("post-upgrade").unwrap().is_none());
    assert!(storage.get_transcript("pre-upgrade").unwrap().is_some());
    assert_eq!(stage_count(&storage), 0);

    let integrity: String = storage
        .lock()
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    drop(storage);
    cleanup(&path);
}

fn insert_stage(storage: &EchoStorage, id: &str) {
    storage
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO transcript_stages(transcript_id,name,ms) VALUES(?1,'stopToPasteMs',42.5)",
            [id],
        )
        .unwrap();
}

fn stage_count(storage: &EchoStorage) -> u64 {
    storage
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM transcript_stages", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn local_marker_survives_switches_and_damaged_source_never_defaults_to_hosted() {
    for damage in [
        "DELETE FROM settings",
        "UPDATE settings SET value_json=json_remove(value_json,'$.transcriptionSource')",
        "UPDATE settings SET value_json=json_set(value_json,'$.transcriptionSource',null)",
        "UPDATE settings SET value_json=json_set(value_json,'$.transcriptionSource','unknown')",
        r#"UPDATE settings SET value_json='{"transcriptionSource":"local",' || substr(value_json,2)"#,
        "DELETE FROM schema_meta WHERE key='transcription_source'",
        "UPDATE schema_meta SET value='0' WHERE key='transcription_source'",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.sqlite3");
        let storage = initialized(&path);
        let patch = |source| SettingsPatch {
            transcription_source: Some(source),
            ..Default::default()
        };
        let raw = || {
            storage
                .lock()
                .unwrap()
                .query_row("SELECT value_json FROM settings", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
        };
        storage
            .update_settings(0, patch(TranscriptionSource::Hosted))
            .unwrap();
        assert!(!raw().contains("transcriptionSource"));
        assert!(storage
            .update_settings(0, patch(TranscriptionSource::Local))
            .is_err());
        assert!(!raw().contains("transcriptionSource"));
        let update = storage
            .update_settings(1, patch(TranscriptionSource::Local))
            .unwrap();
        assert_eq!(update.changed_fields, [SettingsField::TranscriptionSource]);
        assert_eq!(initialized(&path).read_settings().unwrap(), update.current);
        storage
            .update_settings(2, patch(TranscriptionSource::Hosted))
            .unwrap();
        storage
            .update_settings(3, SettingsPatch::default())
            .unwrap();
        assert!(raw().contains("transcriptionSource"));
        storage.lock().unwrap().execute(damage, []).unwrap();
        assert!(storage.read_settings().is_err());
        assert!(storage
            .update_settings(4, patch(TranscriptionSource::Hosted))
            .is_err());
        drop(storage);
        assert!(EchoStorage::open(&path).unwrap().initialize().is_err());
    }
    assert!(serde_json::from_str::<SettingsPatch>(r#"{"transcriptionSource":null}"#).is_err());
}

#[test]
fn local_stages_commit_and_expire_with_only_their_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("history.sqlite3");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("hosted", "9998-01-01T00:00:00Z"))
        .unwrap();
    let mut row = transcript("local", "2000-01-01T00:00:00Z");
    row.provider_id = "local".into();
    row.provider_model = Some(LOCAL_MODEL.into());
    let stages = Some(LocalStages {
        load_ms: Some(14.),
        run_ms: 28.,
    });
    assert!(storage.append_with_stages(row.clone(), stages).is_err());
    row.language = None;
    row.prompt = None;
    assert!(storage
        .append_with_stages(
            row.clone(),
            Some(LocalStages {
                load_ms: Some(2.),
                run_ms: -1.
            })
        )
        .is_err());
    assert!(storage.get_transcript("local").unwrap().is_none());
    storage.append_with_stages(row, stages).unwrap();
    let count = |s: &EchoStorage| {
        s.lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM transcript_stages", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap()
    };
    assert_eq!(count(&storage), 2);
    drop(storage);
    let reopened = initialized(&path);
    assert_eq!(count(&reopened), 0);
    assert!(reopened.get_transcript("hosted").unwrap().is_some());
}

#[test]
fn apple_destination_survives_reopen_and_rejects_damaged_evidence() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    let patch = |json| serde_json::from_value::<SettingsPatch>(json).unwrap();
    let local = storage
        .update_settings(
            0,
            patch(serde_json::json!({"transcriptionSource":"local","language":"fr"})),
        )
        .unwrap();
    let raw = |db: &Connection| {
        db.query_row("SELECT value_json FROM settings", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    assert!(!raw(&storage.lock().unwrap()).contains("localModel"));
    assert_eq!(initialized(&path).read_settings().unwrap(), local.current);
    let apple = patch(serde_json::json!({"localModel":"apple-speech","appleSpeechLocale":"en-US"}));
    assert!(storage.update_settings(0, apple.clone()).is_err());
    let saved = storage.update_settings(1, apple).unwrap();
    assert_eq!(
        saved.changed_fields,
        [SettingsField::LocalModel, SettingsField::AppleSpeechLocale]
    );
    assert_eq!(saved.current.settings.language.as_deref(), Some("fr"));
    assert_eq!(initialized(&path).read_settings().unwrap(), saved.current);
    let json = raw(&storage.lock().unwrap());
    for field in ["localModel", "appleSpeechLocale", "transcriptionSource"] {
        let mut missing: serde_json::Value = serde_json::from_str(&json).unwrap();
        let value = missing.as_object_mut().unwrap().remove(field).unwrap();
        for damaged in [
            missing.to_string(),
            format!(r#"{{"{field}":{value},{}"#, &json[1..]),
        ] {
            storage
                .lock()
                .unwrap()
                .execute("UPDATE settings SET value_json=?1", [damaged])
                .unwrap();
            assert!(storage.read_settings().is_err());
            assert!(EchoStorage::open(&path).unwrap().initialize().is_err());
        }
    }
    for damaged in [
        json.replace("en-US", "en-GB"),
        json.replace("apple-speech", LOCAL_MODEL),
        json.replace("\"local\"", "\"hosted\""),
    ] {
        storage
            .lock()
            .unwrap()
            .execute("UPDATE settings SET value_json=?1", [damaged])
            .unwrap();
        assert!(storage.read_settings().is_err());
    }
    storage
        .lock()
        .unwrap()
        .execute("UPDATE settings SET value_json=?1", [json])
        .unwrap();
    storage
        .update_settings(2, patch(serde_json::json!({"localModel":LOCAL_MODEL})))
        .unwrap();
    storage
        .update_settings(
            3,
            patch(serde_json::json!({"transcriptionSource":"hosted"})),
        )
        .unwrap();
    let saved = initialized(&path).read_settings().unwrap();
    assert_eq!(
        serde_json::to_value(saved.settings).unwrap()["appleSpeechLocale"],
        "en-US"
    );
    storage
        .lock()
        .unwrap()
        .execute(
            "UPDATE schema_meta SET value='1' WHERE key='transcription_source'",
            [],
        )
        .unwrap();
    assert!(storage.read_settings().is_err());
}

#[test]
fn local_history_requires_exact_provenance_and_reopens_both_parakeets_apple_and_hosted() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let hosted = transcript("hosted", "9998-01-01T00:00:00Z");
    storage.append_transcript(hosted.clone()).unwrap();
    // History keeps every model Echo ever offered.
    let other_models = [
        ("scribe_v2", "elevenlabs-scribe-v2"),
        ("scribe_v3", "elevenlabs-scribe-v3"),
        ("grok-voice-transcribe-2.0", "xai-stt"),
        ("voxtral-mini-transcribe-3-0", "mistral-voxtral-3"),
    ]
    .map(|(model, provider)| {
        let mut row = hosted.clone();
        row.id = model.into();
        row.provider_id = provider.into();
        row.provider_model = Some(model.into());
        storage.append_transcript(row.clone()).unwrap();
        row
    });
    let mut unknown = hosted.clone();
    unknown.id = "unknown".into();
    unknown.provider_id = "elevenlabs-scribe-v1".into();
    assert_eq!(
        storage.append_transcript(unknown).unwrap_err(),
        StorageError::Validation("providerId")
    );
    let mut row = hosted.clone();
    row.provider_id = "local".into();
    row.id = "apple".into();
    row.provider_model = Some(APPLE_MODEL.into());
    let stages = Some(LocalStages {
        load_ms: None,
        run_ms: 1.,
    });
    assert!(storage.append_with_stages(row.clone(), stages).is_err());
    row.prompt = None;
    for tag in [
        None,
        Some(" en-US"),
        Some("en--US"),
        Some("en_US"),
        Some("en-US "),
    ] {
        row.language = tag.map(str::to_owned);
        assert!(storage.append_with_stages(row.clone(), stages).is_err());
    }
    row.language = Some("zh-Hant-TW".into());
    storage.append_with_stages(row.clone(), stages).unwrap();
    let mut q4 = row.clone();
    q4.id = "q4".into();
    q4.provider_model = Some(LOCAL_MODEL.into());
    q4.language = None;
    storage.append_with_stages(q4.clone(), stages).unwrap();
    let mut q8 = q4.clone();
    q8.id = "q8".into();
    q8.provider_model = Some("parakeet-v3-q8-0".into());
    for model in [
        None,
        Some("local"),
        Some("parakeet-v3"),
        Some("parakeet-v3-q8-0 "),
    ] {
        let mut invalid = q8.clone();
        invalid.provider_model = model.map(str::to_owned);
        assert!(storage.append_with_stages(invalid, stages).is_err());
    }
    for valid in [&q4, &q8] {
        let mut invalid = valid.clone();
        invalid.id = "invalid".into();
        invalid.language = Some("en-US".into());
        assert!(storage.append_with_stages(invalid.clone(), stages).is_err());
        invalid.language = None;
        invalid.prompt = Some("hint".into());
        assert!(storage.append_with_stages(invalid.clone(), stages).is_err());
        invalid.prompt = None;
        invalid.source = "web".into();
        assert!(storage.append_with_stages(invalid, stages).is_err());
    }
    storage.append_with_stages(q8.clone(), stages).unwrap();
    drop(storage);
    let page = initialized(&path).list_history(10, None).unwrap();
    assert_eq!(page.total_count, 8);
    for expected in [hosted, row, q4, q8].into_iter().chain(other_models) {
        assert!(page.records.iter().any(|item| item.record == expected));
    }
}

#[test]
fn q8_evidence_survives_restarts_metadata_and_first_apple_choice() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    let patch = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
    let read = || initialized(&path).read_settings().unwrap();
    let assert_saved = |source, model, locale: Option<&str>| {
        let saved = read().settings;
        assert_eq!(serde_json::to_value(saved.local_model).unwrap(), model);
        assert_eq!(
            serde_json::to_value(saved.transcription_source).unwrap(),
            source
        );
        assert_eq!(saved.apple_speech_locale.as_deref(), locale);
        let marker: String = storage
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM schema_meta WHERE key='transcription_source'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let expected = if let Some(tag) = locale {
            json!([2, source, model, tag])
        } else {
            json!([3, source, model])
        };
        assert_eq!(marker, expected.to_string());
    };
    let save = |value| {
        storage
            .update_settings(read().revision, patch(value))
            .unwrap()
    };
    save(json!({"transcriptionSource":"local","localModel":LOCAL_MODEL_Q8}));
    assert_saved("local", LOCAL_MODEL_Q8, None);
    storage
        .set_provider_key_saved("groq-whisper-turbo", true)
        .unwrap();
    assert_saved("local", LOCAL_MODEL_Q8, None);
    save(json!({"transcriptionSource":"hosted"}));
    assert_saved("hosted", LOCAL_MODEL_Q8, None);
    save(json!({"transcriptionSource":"local"}));
    assert_saved("local", LOCAL_MODEL_Q8, None);
    let before = read();
    let mut registrations = vec![];
    let result = storage.update_settings_with_login_item_using(
        before.revision,
        patch(json!({"localModel":LOCAL_MODEL,"launchAtLogin":true})),
        |on| {
            registrations.push(on);
            Ok::<_, StorageError>(())
        },
        |_| Err(rusqlite::Error::ExecuteReturnedResults),
    );
    assert_eq!(result.unwrap_err(), StorageError::Database);
    assert_eq!(registrations, [true, false]);
    assert_eq!(read(), before);
    save(json!({"localModel":LOCAL_MODEL}));
    assert_saved("local", LOCAL_MODEL, None);
    save(json!({"localModel":LOCAL_MODEL_Q8}));
    save(json!({"transcriptionSource":"hosted"}));
    save(json!({"transcriptionSource":"local","localModel":LOCAL_MODEL}));
    assert_saved("local", LOCAL_MODEL, None);
    save(json!({"localModel":"apple-speech","appleSpeechLocale":"fr-CA"}));
    assert_saved("local", APPLE_MODEL, Some("fr-CA"));
    for model in [LOCAL_MODEL_Q8, LOCAL_MODEL] {
        save(json!({"localModel":model}));
        assert_saved("local", model, Some("fr-CA"));
        save(json!({"transcriptionSource":"hosted"}));
        assert_saved("hosted", model, Some("fr-CA"));
        save(json!({"transcriptionSource":"local"}));
    }
}

#[test]
fn q8_rejects_unknown_models_and_damaged_or_missing_evidence() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    for invalid in [
        json!(null),
        json!("parakeet-v3-q8"),
        json!("parakeet-v3-q8-0 "),
        json!(1),
        json!({"parakeet-v3-q8-0":null}),
    ] {
        assert!(serde_json::from_value::<SettingsPatch>(json!({"localModel":invalid})).is_err());
        let mut persisted = serde_json::to_value(PersistedSettings::default()).unwrap();
        persisted["localModel"] = invalid;
        assert!(serde_json::from_value::<PersistedSettings>(persisted).is_err());
    }
    let patch =
        serde_json::from_value(json!({"transcriptionSource":"local","localModel":LOCAL_MODEL_Q8}))
            .unwrap();
    storage.update_settings(0, patch).unwrap();
    let db = Connection::open(&path).unwrap();
    let original: String = db
        .query_row("SELECT value_json FROM settings", [], |r| r.get(0))
        .unwrap();
    let reject = |raw: &str| {
        db.execute("UPDATE settings SET value_json=?1", [raw])
            .unwrap();
        assert_eq!(storage.read_settings().unwrap_err(), StorageError::Database);
        assert_eq!(
            storage
                .update_settings(1, SettingsPatch::default())
                .unwrap_err(),
            StorageError::Database
        );
        assert!(EchoStorage::open(&path).unwrap().initialize().is_err());
    };
    for field in ["localModel", "transcriptionSource"] {
        let mut missing: serde_json::Value = serde_json::from_str(&original).unwrap();
        let value = missing.as_object_mut().unwrap().remove(field).unwrap();
        reject(&missing.to_string());
        missing[field] = json!(null);
        reject(&missing.to_string());
        reject(&format!(r#"{{"{field}":{value},{}"#, &original[1..]));
    }
    reject(&original.replace(r#""parakeet-v3-q8-0""#, r#"{"parakeet-v3-q8-0":null}"#));
    reject(&original.replace(r#""local""#, r#"{"local":null}"#));
    reject(&original.replace(LOCAL_MODEL_Q8, LOCAL_MODEL));
    reject(&original.replace(r#""local""#, r#""hosted""#));
    reject(&format!(r#"{{"appleSpeechLocale":null,{}"#, &original[1..]));
    reject("{broken");
    db.execute(
        "UPDATE schema_meta SET value='1' WHERE key='transcription_source'",
        [],
    )
    .unwrap();
    reject(&original);
    db.execute(
        "DELETE FROM schema_meta WHERE key='transcription_source'",
        [],
    )
    .unwrap();
    reject(&original);
}

#[test]
fn language_preferences_reopen_and_reject_inconsistent_updates_atomically() {
    use serde_json::json;
    for tag in ["pt-BR", "zh-Hant-TW", "EN-us"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("db");
        let db = initialized(&path);
        let settings =
            |db: &EchoStorage| serde_json::to_value(db.read_settings().unwrap().settings).unwrap();
        assert_eq!(settings(&db)["languageMode"], "automatic");
        let connection = rusqlite::Connection::open(&path).unwrap();
        let row = || -> serde_json::Value {
            let raw: String = connection
                .query_row("SELECT value_json FROM settings", [], |r| r.get(0))
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        let mut legacy = row();
        for key in ["languageMode", "favoriteLanguages", "unlistedLanguage"] {
            assert!(legacy.get(key).is_none());
        }
        legacy["language"] = json!(tag);
        connection
            .execute("UPDATE settings SET value_json=?1", [legacy.to_string()])
            .unwrap();
        assert_eq!(settings(&db)["languageMode"], "fixed");
        let dynamic =
            json!({"languageMode":"dynamic","language":null,"favoriteLanguages":["es","en"]});
        let saved = db
            .update_settings(0, serde_json::from_value(dynamic).unwrap())
            .unwrap();
        assert_eq!(saved.changed_fields.len(), 4);
        drop(db);
        let db = initialized(&path);
        let current = settings(&db);
        assert_eq!(current["languageMode"], "dynamic");
        assert_eq!(current["favoriteLanguages"], json!(["es", "en"]));
        assert_eq!(current["unlistedLanguage"], tag);
        assert!(current["language"].is_null());
        for bad in [
            json!({"languageMode":null}),
            json!({"favoriteLanguages":null}),
            json!({"languageMode":"fixed"}),
            json!({"language":"invalid_tag"}),
            json!({"languageMode":"automatic","language":"en"}),
            json!({"favoriteLanguages":["en"]}),
            json!({"favoriteLanguages":["es","es"]}),
            json!({"favoriteLanguages":["en","XX"]}),
            json!({"favoriteLanguages":["en","es","pt","fr","de","it","nl","ja","ko","zh","fr"]}),
            json!({"unlistedLanguage":"en"}),
            json!({"unlistedLanguage":" "}),
        ] {
            if let Ok(patch) = serde_json::from_value(bad.clone()) {
                assert!(db.update_settings(1, patch).is_err(), "{bad}");
            }
            assert_eq!(db.read_settings().unwrap(), saved.current);
        }
        let patch = |value| serde_json::from_value(value).unwrap();
        assert!(db
            .update_settings(0, patch(json!({"language":tag})))
            .is_err());
        db.update_settings(1, patch(json!({"language":"en"})))
            .unwrap();
        assert_eq!(settings(&db)["unlistedLanguage"], tag);
        db.update_settings(2, patch(json!({"language":tag,"favoriteLanguages":[]})))
            .unwrap();
        assert_eq!(row(), legacy);
        db.update_settings(3, patch(json!({"language":null})))
            .unwrap();
        assert_eq!(settings(&db)["languageMode"], "automatic");
        assert_eq!(settings(&db)["unlistedLanguage"], tag);
    }
}

// Keep: an older build rejects a settings key it does not know, so a row with both model
// switches off must keep the bytes that build wrote. The literal is value_json as stored by
// commit 9326d10, the last build without the switches.
#[test]
fn rows_with_both_model_switches_off_match_the_build_before_them() {
    const EARLIER: &str = r#"{"customPrompt":"Invented note","debugLoggingEnabled":true,"fallbackShortcut":"CommandOrControl+Shift+Space","favoriteLanguages":["es","en","pt"],"historyRetentionDays":30,"language":null,"languageMode":"dynamic","launchAtLogin":false,"pasteAfterTranscription":true,"phrasebookTerms":["Zorvex"],"providerId":"deepgram-nova-3","providerKeySaved":{"deepgram-nova-3":false,"elevenlabs-scribe-v2":false,"groq-whisper-turbo":false,"mistral-voxtral-3":false,"openai-gpt-4o-mini-transcribe":false,"xai-stt":false},"providerKeyStatuses":{},"pushToTalkShortcut":"Fn","recopyOnDoubleTap":true,"restoreClipboard":true,"runInBackground":false,"voiceIsolation":true}"#;
    let path = test_database("model-switches");
    let storage = initialized(&path);
    let connection = Connection::open(&path).unwrap();
    let stored = || {
        connection
            .query_row("SELECT value_json FROM settings WHERE id=1", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
    };
    // The same choices, saved by this build.
    storage
        .update_settings(
            0,
            serde_json::from_value(serde_json::json!({
                "pushToTalkShortcut": "Fn",
                "providerId": "deepgram-nova-3",
                "voiceIsolation": true,
                "languageMode": "dynamic",
                "favoriteLanguages": ["es", "en", "pt"],
                "phrasebookTerms": ["Zorvex"],
                "customPrompt": "Invented note",
                "debugLoggingEnabled": true
            }))
            .unwrap(),
        )
        .unwrap();
    // This build no longer writes `false` for the two models it removed. That build reads a
    // missing marker as false.
    let expected = EARLIER
        .replace(r#""mistral-voxtral-3":false,"#, "")
        .replace(r#","xai-stt":false"#, "");
    assert_eq!(stored(), expected);

    // The earlier build's row loads with both switches off and survives unrelated saves.
    connection
        .execute("UPDATE settings SET value_json=?1", [EARLIER])
        .unwrap();
    let loaded = storage.read_settings().unwrap();
    assert!(!loaded.settings.scribe_keep_fillers);
    assert!(!loaded.settings.deepgram_share_audio);
    for debug in [false, true] {
        let revision = storage.read_settings().unwrap().revision;
        let patch = SettingsPatch {
            debug_logging_enabled: Some(debug),
            ..Default::default()
        };
        storage.update_settings(revision, patch).unwrap();
    }
    assert_eq!(stored(), expected);
    drop(storage);
    cleanup(&path);
}

/// A settings row as 0.5.2 wrote it. The shape and the values come from
/// `git show v0.5.2:src-tauri/src/storage/models.rs`, lines 53 to 110.
fn row_0_5_2(id: &str, statuses: serde_json::Value, saved: &[&str]) -> String {
    const ROW: &str = r#"{"pushToTalkShortcut":"Fn","fallbackShortcut":"CommandOrControl+Shift+Space","providerId":"<ID>","providerKeyStatuses":<STATUSES>,"providerKeySaved":{"deepgram-nova-3":false,"elevenlabs-scribe-v2":false,"groq-whisper-turbo":true,"mistral-voxtral-3":false,"openai-gpt-4o-mini-transcribe":false,"xai-stt":false},"phrasebookTerms":[],"language":"pt-BR","customPrompt":null,"pasteAfterTranscription":true,"restoreClipboard":false,"recopyOnDoubleTap":true,"debugLoggingEnabled":false,"historyRetentionDays":90,"runInBackground":true,"launchAtLogin":true}"#;
    let mut row = ROW
        .replace("<ID>", id)
        .replace("<STATUSES>", &statuses.to_string());
    for account in saved {
        let marker = format!(r#""{account}":false"#);
        assert!(row.contains(&marker));
        row = row.replace(&marker, &format!(r#""{account}":true"#));
    }
    row
}

/// What 0.5.2 reads from `row`, or why it refuses it: the rules of `read` and `validate` in
/// `git show v0.5.2:src-tauri/src/storage/{settings,validation}.rs`. Returns the model and
/// the accounts it treats as saved.
fn read_by_0_5_2(row: &str) -> Result<(String, Vec<String>), String> {
    const IDS: [&str; 6] = [
        "groq-whisper-turbo",
        "openai-gpt-4o-mini-transcribe",
        "xai-stt",
        "elevenlabs-scribe-v2",
        "deepgram-nova-3",
        "mistral-voxtral-3",
    ];
    const FIELDS: [&str; 15] = [
        "pushToTalkShortcut",
        "fallbackShortcut",
        "providerId",
        "providerKeyStatuses",
        "providerKeySaved",
        "phrasebookTerms",
        "language",
        "customPrompt",
        "pasteAfterTranscription",
        "restoreClipboard",
        "recopyOnDoubleTap",
        "debugLoggingEnabled",
        "historyRetentionDays",
        "runInBackground",
        "launchAtLogin",
    ];
    let row: serde_json::Value = serde_json::from_str(row).unwrap();
    let fields = row.as_object().unwrap();
    if let Some(field) = fields.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(format!("unknown field {field}"));
    }
    assert_eq!(fields.len(), FIELDS.len(), "0.5.2 requires every field");
    let id = row["providerId"].as_str().unwrap();
    let saved = row["providerKeySaved"].as_object().unwrap();
    let statuses = row["providerKeyStatuses"].as_object().unwrap();
    let mut named = saved.keys().chain(statuses.keys()).map(String::as_str);
    if let Some(unknown) = named.by_ref().chain([id]).find(|id| !IDS.contains(id)) {
        return Err(format!("unknown model {unknown}"));
    }
    assert!(statuses
        .values()
        .all(|status| ["unchecked", "valid", "invalid"].contains(&status.as_str().unwrap())));
    // A missing marker reads as false there.
    let saved = saved.iter().filter(|(_, saved)| **saved == true);
    Ok((id.into(), saved.map(|(id, _)| id.clone()).collect()))
}

/// A saved Hosted model, the key statuses and the accounts with a saved key.
type RetiredCase = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [&'static str],
);

const RETIRED_CASES: [RetiredCase; 7] = [
    (
        "elevenlabs-scribe-v2",
        &[("elevenlabs-scribe-v2", "valid")],
        &["elevenlabs-scribe-v2"],
    ),
    ("elevenlabs-scribe-v2", &[], &[]),
    ("xai-stt", &[("xai-stt", "valid")], &["xai-stt"]),
    ("xai-stt", &[], &[]),
    (
        "mistral-voxtral-3",
        &[("mistral-voxtral-3", "invalid")],
        &["mistral-voxtral-3"],
    ),
    ("mistral-voxtral-3", &[], &[]),
    // Another model is in use, and two keys are left over.
    (
        "groq-whisper-turbo",
        &[("xai-stt", "valid"), ("mistral-voxtral-3", "unchecked")],
        &["mistral-voxtral-3", "xai-stt"],
    ),
];

// Keep: every 0.5.2 destination opens without a write, and unrelated saves leave a row that
// 0.5.2 still opens on the same model with the same saved keys.
#[test]
fn rows_from_0_5_2_keep_their_destination_through_unrelated_saves() {
    for (id, statuses, saved) in RETIRED_CASES {
        for local in [false, true] {
            let path = test_database("from-0.5.2");
            drop(initialized(&path));
            let connection = Connection::open(&path).unwrap();
            let written: std::collections::BTreeMap<_, _> = statuses.iter().copied().collect();
            let mut original = row_0_5_2(id, serde_json::json!(written), saved);
            if local {
                original = original.replacen('{', r#"{"transcriptionSource":"local","#, 1);
                connection
                    .execute(
                        "INSERT INTO schema_meta(key,value) VALUES('transcription_source','1')",
                        [],
                    )
                    .unwrap();
            }
            connection
                .execute("UPDATE settings SET revision=7,value_json=?1", [&original])
                .unwrap();
            let stored = || -> (u64, String) {
                connection
                    .query_row("SELECT revision,value_json FROM settings", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .unwrap()
            };
            let case = format!("{id} saved={saved:?} local={local}");
            let moved = id == "elevenlabs-scribe-v2";
            let opened_as = if moved { "elevenlabs-scribe-v3" } else { id };
            let check = |storage: &EchoStorage| {
                let settings = storage.read_settings().unwrap().settings;
                assert_eq!(settings.provider_id, opened_as, "{case}");
                assert_eq!(settings.moved_from_scribe_v2, moved, "{case}");
                let retired = ["xai-stt", "mistral-voxtral-3"].contains(&id);
                assert_eq!(settings.needs_hosted_model(), retired && !local, "{case}");
                let wire = serde_json::to_value(&settings).unwrap();
                assert_eq!(
                    wire.get("movedFromScribeV2"),
                    moved.then_some(&serde_json::json!(true)),
                    "{case}"
                );
                for account in ["elevenlabs-scribe-v2", "xai-stt", "mistral-voxtral-3"] {
                    assert_eq!(
                        settings.provider_key_saved.get(account) == Some(&true),
                        saved.contains(&account),
                        "{case}: {account}"
                    );
                }
                let key = moved && !saved.is_empty();
                let scribe = settings.provider_key_statuses.get("elevenlabs-scribe-v2");
                assert_eq!(scribe.is_some(), key, "{case}");
                // A removed model's key status says nothing any more. Its marker stays.
                for account in ["xai-stt", "mistral-voxtral-3"] {
                    assert_eq!(settings.provider_key_statuses.get(account), None, "{case}");
                }
                settings
            };
            for _ in 0..2 {
                check(&initialized(&path));
                assert_eq!(stored(), (7, original.clone()), "{case}: read wrote");
            }

            let storage = initialized(&path);
            let save = |patch: serde_json::Value| {
                let revision = storage.read_settings().unwrap().revision;
                let patch = serde_json::from_value(patch).unwrap();
                storage.update_settings(revision, patch).unwrap()
            };
            let update = save(serde_json::json!({"debugLoggingEnabled": true}));
            assert_eq!(update.changed_fields, [SettingsField::DebugLoggingEnabled]);
            let revision = storage.read_settings().unwrap().revision;
            storage
                .update_settings(
                    revision,
                    test_support::status_patch("groq-whisper-turbo", "valid"),
                )
                .unwrap();
            storage
                .set_provider_key_saved("deepgram-nova-3", true)
                .unwrap();
            check(&storage);
            let mut keys: Vec<_> = ["deepgram-nova-3", "groq-whisper-turbo"]
                .into_iter()
                .chain(saved.iter().copied())
                .map(str::to_owned)
                .collect();
            keys.sort();
            let after = stored().1;
            assert!(!after.contains("movedFromScribeV2"), "{case}");
            let row: serde_json::Value = serde_json::from_str(&after).unwrap();
            for account in ["xai-stt", "mistral-voxtral-3"] {
                assert_eq!(row["providerKeyStatuses"].get(account), None, "{case}");
            }
            if local {
                let refused = read_by_0_5_2(&after).unwrap_err();
                assert_eq!(refused, "unknown field transcriptionSource", "{case}");
            } else {
                // `languageMode` is the only newer rule a 0.5.2 row meets, and it stays out.
                assert_eq!(read_by_0_5_2(&after), Ok((id.into(), keys)), "{case}");
            }
            drop(storage);
            drop(connection);
            cleanup(&path);
        }
    }
}

// Keep: the move to Scribe v3 ends with a model choice and with nothing else. A stored v3
// row cannot open in 0.5.2 until another model is chosen.
#[test]
fn the_scribe_move_ends_only_with_a_saved_model_choice() {
    use serde_json::json;
    for (patch, provider) in [
        (
            json!({"providerId": "elevenlabs-scribe-v3"}),
            "elevenlabs-scribe-v3",
        ),
        (
            json!({"providerId": "openai-gpt-4o-mini-transcribe"}),
            "openai-gpt-4o-mini-transcribe",
        ),
        (
            json!({"transcriptionSource": "local"}),
            "elevenlabs-scribe-v3",
        ),
        (
            json!({"localModel": LOCAL_MODEL_Q8}),
            "elevenlabs-scribe-v3",
        ),
    ] {
        let path = test_database("scribe-move");
        let storage = initialized(&path);
        let stored = || -> String {
            Connection::open(&path)
                .unwrap()
                .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
                .unwrap()
        };
        let row = row_0_5_2("elevenlabs-scribe-v2", json!({}), &["elevenlabs-scribe-v2"]);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE settings SET value_json=?1", [&row])
            .unwrap();
        // Naming the current source and model again is not a choice.
        let same = json!({"transcriptionSource": "hosted", "localModel": LOCAL_MODEL});
        let unchanged = storage
            .update_settings(0, serde_json::from_value(same).unwrap())
            .unwrap();
        assert!(unchanged.changed_fields.is_empty());
        assert!(unchanged.current.settings.moved_from_scribe_v2);
        assert!(stored().contains(r#""providerId":"elevenlabs-scribe-v2""#));
        // A stale choice changes nothing.
        let patch: SettingsPatch = serde_json::from_value(patch).unwrap();
        assert!(storage.update_settings(0, patch.clone()).is_err());
        assert!(
            storage
                .read_settings()
                .unwrap()
                .settings
                .moved_from_scribe_v2
        );

        let chosen = storage.update_settings(1, patch).unwrap();
        assert!(chosen.changed_fields.contains(&SettingsField::ProviderId));
        assert!(!chosen.current.settings.moved_from_scribe_v2);
        assert_eq!(chosen.current.settings.provider_id, provider);
        assert!(chosen.current.settings.provider_key_saved["elevenlabs-scribe-v2"]);
        drop(storage);
        let storage = initialized(&path);
        assert_eq!(storage.read_settings().unwrap(), chosen.current);
        if provider == "elevenlabs-scribe-v3" {
            assert!(read_by_0_5_2(&stored()).is_err());
        }
        // The documented way back, for a row without newer Local evidence.
        if chosen.current.settings.transcription_source == TranscriptionSource::Hosted
            && chosen.current.settings.local_model == LocalModel::Parakeet
        {
            let back = json!({"providerId": "groq-whisper-turbo"});
            storage
                .update_settings(2, serde_json::from_value(back).unwrap())
                .unwrap();
            let keys = vec!["elevenlabs-scribe-v2".into(), "groq-whisper-turbo".into()];
            assert_eq!(
                read_by_0_5_2(&stored()),
                Ok(("groq-whisper-turbo".into(), keys))
            );
        }
        drop(storage);
        cleanup(&path);
    }
}

// Keep: with Apple Speech active its language is part of the destination, so a new one is a
// choice. While another destination is active, the saved language is not.
#[test]
fn an_active_apple_language_change_ends_the_scribe_move() {
    use serde_json::json;
    for (source, model, ends) in [
        ("local", "apple-speech", true),
        ("hosted", "apple-speech", false),
        ("local", LOCAL_MODEL_Q8, false),
    ] {
        let path = test_database("scribe-move-apple");
        let storage = initialized(&path);
        let save = |patch: serde_json::Value| {
            let revision = storage.read_settings().unwrap().revision;
            let patch = serde_json::from_value(patch).unwrap();
            storage.update_settings(revision, patch).unwrap().current
        };
        save(
            json!({"transcriptionSource": source, "localModel": model, "appleSpeechLocale": "en-US"}),
        );
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE settings SET value_json=json_set(value_json,'$.providerId','elevenlabs-scribe-v2')",
                [],
            )
            .unwrap();
        for patch in [
            json!({"debugLoggingEnabled": true}),
            json!({"appleSpeechLocale": "en-US"}),
        ] {
            assert!(save(patch).settings.moved_from_scribe_v2);
        }
        let saved = save(json!({"appleSpeechLocale": "fr-CA"}));
        assert_eq!(saved.settings.apple_speech_locale.as_deref(), Some("fr-CA"));
        assert_eq!(
            saved.settings.moved_from_scribe_v2, !ends,
            "{source} {model}"
        );
        drop(storage);
        let storage = initialized(&path);
        assert_eq!(storage.read_settings().unwrap(), saved);
        drop(storage);
        cleanup(&path);
    }
}

// Keep: a removed model can only be left, never chosen, and no input can claim the move.
#[test]
fn removed_models_cannot_be_chosen_and_the_move_cannot_be_forged() {
    use serde_json::json;
    assert!(serde_json::from_value::<SettingsPatch>(json!({"movedFromScribeV2": false})).is_err());
    let path = test_database("removed-choice");
    let storage = initialized(&path);
    let write = |row: &str| {
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE settings SET value_json=?1", [row])
            .unwrap()
    };
    let xai = row_0_5_2("xai-stt", json!({}), &["xai-stt"]);
    write(&xai.replacen('{', r#"{"movedFromScribeV2":true,"#, 1));
    assert!(storage.read_settings().is_err());
    write(&xai);
    let refused_patch = |patch: SettingsPatch, field| {
        let before = storage.read_settings().unwrap();
        let result = storage.update_settings(before.revision, patch);
        assert_eq!(result.unwrap_err(), StorageError::Validation(field));
        assert_eq!(storage.read_settings().unwrap(), before);
    };
    let refused = |patch: serde_json::Value, field| {
        refused_patch(serde_json::from_value(patch).unwrap(), field)
    };
    for id in [
        "xai-stt",
        "elevenlabs-scribe-v2",
        "mistral-voxtral-3",
        "unknown",
    ] {
        refused(json!({"providerId": id}), "providerId");
    }
    for id in ["xai-stt", "mistral-voxtral-3", "elevenlabs-scribe-v3"] {
        refused_patch(
            test_support::status_patch(id, "valid"),
            "providerKeyStatuses",
        );
    }
    // Local keeps the old choice, and only a current model leads back to Hosted.
    let local = json!({"transcriptionSource": "local"});
    storage
        .update_settings(0, serde_json::from_value(local).unwrap())
        .unwrap();
    assert_eq!(
        storage.read_settings().unwrap().settings.provider_id,
        "xai-stt"
    );
    refused(json!({"transcriptionSource": "hosted"}), "providerId");
    let back = json!({"transcriptionSource": "hosted", "providerId": "deepgram-nova-3"});
    let update = storage
        .update_settings(1, serde_json::from_value(back).unwrap())
        .unwrap();
    assert_eq!(update.current.settings.provider_id, "deepgram-nova-3");
    assert!(update.current.settings.provider_key_saved["xai-stt"]);
    drop(storage);
    cleanup(&path);
}

// Keep: only native code knows what a provider answered. A window can neither claim that a key
// is valid nor hide a rejection, alone or beside another change.
#[test]
fn a_settings_patch_cannot_name_a_key_status_or_marker() {
    for patch in [
        serde_json::json!({"providerKeyStatuses": {"groq-whisper-turbo": "valid"}}),
        serde_json::json!({"language": "fr", "providerKeyStatuses": {"groq-whisper-turbo": "unchecked"}}),
        serde_json::json!({"providerKeySaved": {"groq-whisper-turbo": true}}),
    ] {
        let read =
            |patch: &serde_json::Value| serde_json::from_value::<SettingsPatch>(patch.clone());
        assert!(read(&patch).is_err(), "{patch}");
        // Nothing else about the patch is refused.
        let mut allowed = patch;
        allowed
            .as_object_mut()
            .unwrap()
            .retain(|field, _| !field.starts_with("providerKey"));
        assert!(read(&allowed).is_ok(), "{allowed}");
    }
}

// Keep: 0.5.2 knows neither the table nor the second Groq item. Whatever Echo records for the
// selected item, that build must find the four speech keys as it left them, and what it writes
// must not disturb the selection.
#[test]
fn a_groq_selection_leaves_the_row_and_the_accounts_0_5_2_uses() {
    let path = test_database("groq-selection-downgrade");
    let storage = initialized(&path);
    let statuses = serde_json::json!({
        "groq-whisper-turbo": "valid", "openai-gpt-4o-mini-transcribe": "invalid",
        "elevenlabs-scribe-v2": "unchecked", "deepgram-nova-3": "valid",
    });
    let others = [
        "openai-gpt-4o-mini-transcribe",
        "elevenlabs-scribe-v2",
        "deepgram-nova-3",
    ];
    let original = row_0_5_2("groq-whisper-turbo", statuses, &others);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let write = |row: &str| {
        connection
            .execute(
                "UPDATE settings SET revision=revision+1,value_json=?1",
                [row],
            )
            .unwrap();
    };
    write(&original);
    let stored = || -> serde_json::Value {
        let row: String = connection
            .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap();
        serde_json::from_str(&row).unwrap()
    };
    let groq = |storage: &EchoStorage| {
        let settings = storage.read_settings().unwrap().settings;
        let status = settings.provider_key_statuses["groq-whisper-turbo"].clone();
        (settings.provider_key_saved["groq-whisper-turbo"], status)
    };
    let before = read_by_0_5_2(&original).unwrap();
    assert_eq!(before.1.len(), 4);
    // Any save drops the markers of removed models without a key. That is not part of this test.
    let accounts = ["groq-whisper-turbo"].into_iter().chain(others);
    let maps = |row: &serde_json::Value| {
        ["providerKeySaved", "providerKeyStatuses"].map(|map| {
            let entry = |account| (account, row[map][account].clone());
            accounts.clone().map(entry).collect::<Vec<_>>()
        })
    };
    let kept = maps(&stored());

    test_support::select_groq_row(&path, "legacy", Some((false, "unchecked")));
    assert_eq!(groq(&storage), (false, "unchecked".into()));
    let revision = storage.read_settings().unwrap().revision;
    let patch = serde_json::json!({"debugLoggingEnabled": true});
    let update = storage
        .update_settings(revision, serde_json::from_value(patch).unwrap())
        .unwrap();
    // The commit reports the selected item, and the row still describes the speech item.
    assert!(!update.current.settings.provider_key_saved["groq-whisper-turbo"]);
    assert_eq!(update.changed_fields, [SettingsField::DebugLoggingEnabled]);
    assert_eq!(maps(&stored()), kept);
    assert_eq!(read_by_0_5_2(&stored().to_string()), Ok(before));
    drop(storage);

    // 0.5.2 records what its own speech key answered.
    let mut downgraded = stored();
    downgraded["providerKeyStatuses"]["groq-whisper-turbo"] = "invalid".into();
    write(&downgraded.to_string());
    let reopened = initialized(&path);
    assert_eq!(groq(&reopened), (false, "unchecked".into()));
    assert_eq!(maps(&stored()), maps(&downgraded));
    drop(reopened);
    drop(connection);
    cleanup(&path);
}

// Keep: a slot decides which key Echo sends to a provider. Echo stops on a row it does not
// understand rather than guess an account.
#[test]
fn an_unknown_credential_row_stops_settings_instead_of_choosing_an_account() {
    let path = test_database("groq-selection-invalid");
    let storage = initialized(&path);
    let connection = rusqlite::Connection::open(&path).unwrap();
    test_support::select_groq_row(&path, "speech", None);
    let before = storage.read_settings().unwrap();
    for (accepted, row) in [
        (true, "'groq','legacy',0,'unchecked'"),
        (true, "'groq','legacy',1,'invalid'"),
        (true, "'anthropic','legacy',1,'valid'"),
        (false, "'groq','speech',1,'valid'"),
        (false, "'groq','speech',NULL,'valid'"),
        (false, "'groq','legacy',NULL,NULL"),
        (false, "'groq','legacy',1,NULL"),
        (false, "'groq','legacy',2,'valid'"),
        (false, "'groq','legacy',1,'Valid'"),
        (false, "'groq','polish',1,'valid'"),
        (false, "'anthropic','speech',NULL,NULL"),
        (false, "'openai','legacy',1,'valid'"),
        (false, "'mistral','legacy',1,'valid'"),
        (false, "'groq','legacy','yes','valid'"),
        (false, "'groq','legacy',1,7.5"),
        (false, "'groq',x'00','1','valid'"),
    ] {
        connection
            .execute_batch(&format!(
                "DELETE FROM provider_credentials; INSERT INTO provider_credentials VALUES({row});"
            ))
            .unwrap();
        // The message names what is unreadable, like any other setting Echo cannot read.
        let unreadable = || Err(StorageError::Validation("providerCredentials"));
        let expected = if accepted { Ok(()) } else { unreadable() };
        assert_eq!(storage.read_settings().map(|_| ()), expected, "{row}");
        let patch = SettingsPatch {
            debug_logging_enabled: Some(true),
            ..Default::default()
        };
        if !accepted {
            assert!(storage.update_settings(before.revision, patch).is_err());
            let reopened = EchoStorage::open(&path).unwrap().initialize();
            assert_eq!(reopened.map(|_| ()), unreadable(), "{row}");
        }
    }
    drop(storage);
    drop(connection);
    cleanup(&path);
}

// Keep: one optional fallback is a choice of its own. It survives a restart and every other
// model choice, changes none of them, and leaves no trace in the row while it is unset.
#[test]
fn hosted_fallback_survives_other_choices_and_leaves_no_key_when_unset() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    initialized(&path);
    let db = Connection::open(&path).unwrap();
    let stored = || -> String {
        db.query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap()
    };
    // Each step opens the database again, as a restart does.
    let save = |patch: serde_json::Value| {
        let storage = initialized(&path);
        let revision = storage.read_settings().unwrap().revision;
        let update = storage
            .update_settings(revision, serde_json::from_value(patch).unwrap())
            .unwrap();
        assert_eq!(initialized(&path).read_settings().unwrap(), update.current);
        serde_json::to_value(update).unwrap()
    };
    let untouched = stored();
    assert!(!untouched.contains("hostedFallback"));
    for patch in [
        json!({}),
        json!({"hostedFallback": null}),
        json!({"debugLoggingEnabled": true}),
        json!({"debugLoggingEnabled": false}),
    ] {
        let mut expected: serde_json::Value = serde_json::from_str(&untouched).unwrap();
        if let Some(debug) = patch.get("debugLoggingEnabled") {
            expected["debugLoggingEnabled"] = debug.clone();
        }
        let saved = save(patch);
        assert_eq!(stored(), expected.to_string());
        // The row omits the key, but a window always receives it. Indexing would hide its absence.
        assert_eq!(
            saved["current"]["settings"].get("hostedFallback"),
            Some(&json!(null))
        );
    }

    let choices = [
        json!({"model": LOCAL_MODEL}),
        json!({"model": LOCAL_MODEL_Q8}),
        json!({"model": APPLE_MODEL, "locale": "en-GB"}),
    ];
    for choice in &choices {
        let saved = save(json!({"hostedFallback": choice}));
        assert_eq!(saved["changedFields"], json!(["hostedFallback"]));
        assert_eq!(saved["current"]["settings"]["hostedFallback"], *choice);
        let mut expected: serde_json::Value = serde_json::from_str(&untouched).unwrap();
        expected["hostedFallback"] = choice.clone();
        assert_eq!(stored(), expected.to_string());
        let again = save(json!({"hostedFallback": choice}));
        assert_eq!(again["changedFields"], json!([]));
        let cleared = save(json!({"hostedFallback": null}));
        assert_eq!(cleared["changedFields"], json!(["hostedFallback"]));
        assert_eq!(stored(), untouched);
    }
    let marker: Option<String> = db
        .query_row(
            "SELECT max(value) FROM schema_meta WHERE key='transcription_source'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marker, None, "a fallback is no evidence of a destination");

    // The Local mode choice (Q8, then Apple in French) and the fallback never touch each other.
    let fallback = &choices[2];
    save(json!({"hostedFallback": fallback}));
    for patch in [
        json!({"providerId": "deepgram-nova-3"}),
        json!({"transcriptionSource": "local", "localModel": LOCAL_MODEL_Q8}),
        json!({"localModel": APPLE_MODEL, "appleSpeechLocale": "fr-CA"}),
        json!({"transcriptionSource": "hosted"}),
        json!({"providerId": "groq-whisper-turbo", "language": "es"}),
    ] {
        let saved = save(patch);
        assert_eq!(saved["current"]["settings"]["hostedFallback"], *fallback);
    }
    let changed = save(json!({"hostedFallback": choices[0]}));
    let mut before = changed["previous"]["settings"].clone();
    assert_eq!(before["localModel"], APPLE_MODEL);
    assert_eq!(before["appleSpeechLocale"], "fr-CA");
    before["hostedFallback"] = choices[0].clone();
    assert_eq!(changed["current"]["settings"], before);
    save(json!({"hostedFallback": null}));
    assert!(!stored().contains("hostedFallback"));
}

// Keep: the stored shape stands on its own, whatever is installed. A choice Echo cannot read is
// never guessed, and a refused change leaves the committed one alone.
#[test]
fn hosted_fallback_refuses_malformed_choices_and_damaged_rows() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    let patch = |value: serde_json::Value| {
        serde_json::from_value::<SettingsPatch>(json!({"hostedFallback": value}))
    };
    let valid = json!({"model": APPLE_MODEL, "locale": "en-US"});
    storage
        .update_settings(0, patch(valid.clone()).unwrap())
        .unwrap();
    let before = storage.read_settings().unwrap();
    let db = Connection::open(&path).unwrap();
    let original: String = db
        .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
        .unwrap();
    let store = |raw: &str| {
        db.execute("UPDATE settings SET value_json=?1", [raw])
            .unwrap();
    };
    for invalid in [
        json!({}),
        json!(LOCAL_MODEL),
        json!([LOCAL_MODEL]),
        json!({"locale": "en-US"}),
        json!({"model": null}),
        json!({"model": "parakeet-v3"}),
        json!({"model": {LOCAL_MODEL: null}}),
        json!({"model": "groq-whisper-turbo"}),
        json!({"model": LOCAL_MODEL, "locale": "en-US"}),
        json!({"model": LOCAL_MODEL_Q8, "locale": null}),
        json!({"model": LOCAL_MODEL, "source": "local"}),
        json!({"model": APPLE_MODEL}),
        json!({"model": APPLE_MODEL, "locale": null}),
        json!({"model": APPLE_MODEL, "locale": ""}),
        json!({"model": APPLE_MODEL, "locale": " en-US"}),
        json!({"model": APPLE_MODEL, "locale": "en_US"}),
        json!({"model": APPLE_MODEL, "locale": "en".repeat(70)}),
    ] {
        if let Ok(patch) = patch(invalid.clone()) {
            assert_eq!(
                storage.update_settings(1, patch).unwrap_err(),
                StorageError::Validation("hostedFallback"),
                "{invalid}"
            );
        }
        assert_eq!(storage.read_settings().unwrap(), before, "{invalid}");
        let mut row: serde_json::Value = serde_json::from_str(&original).unwrap();
        row["hostedFallback"] = invalid.clone();
        store(&row.to_string());
        assert!(storage.read_settings().is_err(), "{invalid}");
        assert!(storage
            .update_settings(1, SettingsPatch::default())
            .is_err());
        assert!(EchoStorage::open(&path).unwrap().initialize().is_err());
        store(&original);
    }
    let member = |text: &str| original.replace(&format!(r#""hostedFallback":{valid}"#), text);
    for damaged in [
        member(r#""hostedFallback":null"#),
        member(&format!(
            r#""hostedFallback":{valid},"hostedFallback":{valid}"#
        )),
        member(r#""hostedFallback":{"model":"apple-speech","locale":"en-GB","locale":"en-US"}"#),
        member(
            r#""hostedFallback":{"model":"parakeet-v3-q4-k-m","model":"apple-speech","locale":"en-US"}"#,
        ),
    ] {
        assert_ne!(damaged, original);
        store(&damaged);
        assert!(storage.read_settings().is_err(), "{damaged}");
    }
    store(&original);
    assert!(storage
        .update_settings(0, patch(json!(null)).unwrap())
        .is_err());
    assert_eq!(storage.read_settings().unwrap(), before);
}

/// A recording a local model finished after `hosted` failed, as native code stores it.
fn fallback_record(id: &str, model: &str, locale: Option<&str>, hosted: &str) -> TranscriptRecord {
    let row = transcript(id, "9998-01-01T00:00:00Z");
    let mut row = serde_json::to_value(row).unwrap();
    row["providerId"] = "local".into();
    row["providerModel"] = model.into();
    row["language"] = locale.into();
    row["prompt"] = serde_json::Value::Null;
    row["fallbackFrom"] = hosted.into();
    serde_json::from_value(row).unwrap()
}

const FALLBACK_STAGES: Option<LocalStages> = Some(LocalStages {
    load_ms: Some(3.),
    run_ms: 7.,
});

// Keep: a fallback row and its provenance exist together or not at all, through every way a
// transcript is written, read or deleted.
#[test]
fn fallback_provenance_commits_reads_and_leaves_with_its_transcript() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let counts = || {
        ["transcripts", "transcript_stages", "transcript_fallbacks"].map(|table| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, u64>(0)
            })
            .unwrap()
        })
    };
    let source = |stored: &StoredTranscript| {
        let stored = serde_json::to_value(stored).unwrap();
        stored["record"].get("fallbackFrom").cloned()
    };
    let row = fallback_record("kept", LOCAL_MODEL, None, "groq-whisper-turbo");

    // Neither half survives when the other one cannot be written.
    let bad_stage = Some(LocalStages {
        load_ms: None,
        run_ms: -1.,
    });
    assert!(storage.append_with_stages(row.clone(), bad_stage).is_err());
    db.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON transcript_fallbacks BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert_eq!(
        storage
            .append_with_stages(row.clone(), FALLBACK_STAGES)
            .unwrap_err(),
        StorageError::Database
    );
    db.execute_batch("DROP TRIGGER refuse").unwrap();
    assert_eq!(counts(), [0, 0, 0]);
    assert_eq!(storage.list_history(1, None).unwrap().revision, 0);

    // Only a model Echo offers for Hosted can have failed, and only a local row can say so.
    for hosted in [
        "",
        "local",
        "groq",
        "xai-stt",
        "elevenlabs-scribe-v2",
        "groq-whisper-turbo ",
    ] {
        let invalid = fallback_record("invalid", LOCAL_MODEL, None, hosted);
        assert_eq!(
            storage
                .append_with_stages(invalid, FALLBACK_STAGES)
                .unwrap_err(),
            StorageError::Validation("transcript.fallbackFrom"),
            "{hosted}"
        );
    }
    let mut hosted = serde_json::to_value(transcript("invalid", "9998-01-01T00:00:00Z")).unwrap();
    hosted["fallbackFrom"] = json!("deepgram-nova-3");
    assert_eq!(
        storage
            .append_transcript(serde_json::from_value(hosted).unwrap())
            .unwrap_err(),
        StorageError::Validation("transcript.fallbackFrom")
    );
    assert_eq!(counts(), [0, 0, 0]);

    let saved = storage
        .append_with_stages(row.clone(), FALLBACK_STAGES)
        .unwrap();
    assert_eq!(counts(), [1, 2, 1]);
    let again = storage
        .append_with_stages(row.clone(), FALLBACK_STAGES)
        .unwrap();
    assert_eq!(
        (again.affected_count, &again.transcript),
        (0, &saved.transcript)
    );
    let other = fallback_record("kept", LOCAL_MODEL, None, "deepgram-nova-3");
    assert_eq!(
        storage
            .append_with_stages(other, FALLBACK_STAGES)
            .unwrap_err(),
        StorageError::TranscriptConflict
    );
    let delivered = storage
        .update_transcript_delivery("kept", 1, "copied", None)
        .unwrap()
        .transcript
        .unwrap();
    assert_eq!(source(&delivered), Some(json!("groq-whisper-turbo")));
    drop(storage);

    let storage = initialized(&path);
    assert_eq!(
        storage.get_transcript("kept").unwrap(),
        Some(delivered.clone())
    );
    assert_eq!(storage.list_history(1, None).unwrap().records, [delivered]);

    // A plain Local row next to it carries no source, not even a null one.
    let mut local = serde_json::to_value(&row).unwrap();
    local.as_object_mut().unwrap().remove("fallbackFrom");
    local["id"] = json!("local");
    let local = storage
        .append_with_stages(serde_json::from_value(local).unwrap(), FALLBACK_STAGES)
        .unwrap();
    assert_eq!(source(&local.transcript.unwrap()), None);
    assert_eq!(counts(), [2, 4, 1]);

    storage.delete_transcript("kept", 2).unwrap();
    assert_eq!(counts(), [1, 2, 0]);
    storage
        .append_with_stages(row.clone(), FALLBACK_STAGES)
        .unwrap();
    let revision = storage.list_history(1, None).unwrap().revision;
    storage.clear_history(revision).unwrap();
    assert_eq!(counts(), [0, 0, 0]);
    storage.append_with_stages(row, FALLBACK_STAGES).unwrap();
    storage
        .purge_history(Some(1), "9999-01-01T00:00:00Z")
        .unwrap();
    assert_eq!(counts(), [0, 0, 0]);
}

// Keep: a window never receives provenance Echo could not have written. Every read that would
// return the damaged row fails, as it does for damaged timings, and other rows stay readable.
// Deleting the row returns none of it, so the user can still remove it.
#[test]
fn history_reads_refuse_damaged_fallback_provenance() {
    let mut returned = vec![];
    for (id, hosted) in [
        ("parakeet", "unknown-model"),
        ("parakeet", "xai-stt"),
        ("hosted", "deepgram-nova-3"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        storage
            .append_transcript(transcript("hosted", "9998-01-01T00:00:00Z"))
            .unwrap();
        for row in [
            fallback_record("apple", APPLE_MODEL, Some("en-GB"), "elevenlabs-scribe-v3"),
            fallback_record("parakeet", LOCAL_MODEL_Q8, None, "deepgram-nova-3"),
        ] {
            storage.append_with_stages(row, FALLBACK_STAGES).unwrap();
        }
        let first_page = || storage.list_history(10, None);
        let later_page = || {
            let cursor = HistoryCursor {
                created_at: "9999-01-01T00:00:00Z".into(),
                id: "cursor".into(),
            };
            storage.list_history(10, Some(cursor))
        };
        let valid = first_page().unwrap().records;
        let sources: Vec<_> = valid
            .iter()
            .map(|row| (row.record.id.as_str(), row.record.fallback_from.as_deref()))
            .collect();
        assert_eq!(
            sources,
            [
                ("parakeet", Some("deepgram-nova-3")),
                ("hosted", None),
                ("apple", Some("elevenlabs-scribe-v3")),
            ]
        );
        assert_eq!(later_page().unwrap().records, valid);

        let db = Connection::open(&path).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO transcript_fallbacks VALUES(?1,?2)",
            [id, hosted],
        )
        .unwrap();
        for (read, refused) in [
            ("get", storage.get_transcript(id).is_err()),
            ("first page", first_page().is_err()),
            ("later page", later_page().is_err()),
            (
                "delivery update",
                storage
                    .update_transcript_delivery(id, 1, "copied", None)
                    .is_err(),
            ),
        ] {
            if !refused {
                returned.push((id, hosted, read));
            }
        }
        assert_eq!(
            storage.get_transcript("apple").unwrap().as_ref(),
            Some(&valid[2])
        );

        let deletions = [("absent", 1), (id, 2), (id, 1)].map(|(id, revision)| {
            storage
                .delete_transcript(id, revision)
                .map(|deletion| (deletion.record_id, deletion.affected_count))
        });
        assert_eq!(
            deletions,
            [
                Err(StorageError::NotFound("transcript")),
                Err(StorageError::RevisionConflict {
                    resource: "transcript",
                    expected: 2,
                    actual: 1,
                }),
                Ok((Some(id.into()), 1)),
            ]
        );
        let left: [u64; 2] = db
            .query_row(
                "SELECT (SELECT count(*) FROM transcripts WHERE id=?1),
                        (SELECT count(*) FROM transcript_fallbacks WHERE transcript_id=?1)",
                [id],
                |row| Ok([row.get(0)?, row.get(1)?]),
            )
            .unwrap();
        assert_eq!(left, [0, 0], "{id}");
        let mut others = valid;
        others.retain(|row| row.record.id != id);
        assert_eq!(first_page().unwrap().records, others);
    }
    assert!(returned.is_empty(), "damaged rows returned: {returned:?}");
}

/// Whether the last build without the key `mode` opens `row`: commit 87c1798 for `scribeMode`, and
/// commit 911c434, which knows that one, for `deepgramMode`. Their `PersistedSettings` refuse a
/// key that neither 0.5.2 nor the list below names.
fn read_by_the_build_before(mode: &str, row: &str) -> Result<(), String> {
    const NEWER: [&str; 13] = [
        "microphoneInput",
        "voiceIsolation",
        "recordingSounds",
        "recordingSoundVolume",
        "transcriptionSource",
        "localModel",
        "appleSpeechLocale",
        "hostedFallback",
        "scribeKeepFillers",
        "deepgramShareAudio",
        "languageMode",
        "favoriteLanguages",
        "unlistedLanguage",
    ];
    let row: serde_json::Value = serde_json::from_str(row).unwrap();
    let old: serde_json::Value =
        serde_json::from_str(&row_0_5_2("groq-whisper-turbo", serde_json::json!({}), &[])).unwrap();
    let known = |key: &str| {
        old.get(key).is_some()
            || NEWER.contains(&key)
            || (key == "scribeMode" && mode == "deepgramMode")
    };
    match row.as_object().unwrap().keys().find(|key| !known(key)) {
        Some(key) => Err(format!("unknown field {key}")),
        None => Ok(()),
    }
}

// Keep: Regular leaves no trace, so a row nobody made Live opens in the build before it. Live
// survives a restart and every other choice, and changes none of them.
#[test]
fn scribe_mode_survives_other_choices_and_leaves_no_key_when_regular() {
    a_mode_survives_other_choices_and_leaves_no_key_when_regular("scribeMode", "deepgramMode");
}

#[test]
fn deepgram_mode_survives_other_choices_and_leaves_no_key_when_regular() {
    a_mode_survives_other_choices_and_leaves_no_key_when_regular("deepgramMode", "scribeMode");
}

/// `mode` and `other` are the keys of the two modes.
fn a_mode_survives_other_choices_and_leaves_no_key_when_regular(mode: &str, other: &str) {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    initialized(&path);
    let db = Connection::open(&path).unwrap();
    let stored = || -> String {
        db.query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap()
    };
    // Each step opens the database again, as a restart does.
    let save = |patch: serde_json::Value| {
        let storage = initialized(&path);
        let revision = storage.read_settings().unwrap().revision;
        let update = storage
            .update_settings(revision, serde_json::from_value(patch).unwrap())
            .unwrap();
        assert_eq!(initialized(&path).read_settings().unwrap(), update.current);
        serde_json::to_value(update).unwrap()
    };
    let untouched = stored();
    assert!(!untouched.contains(mode));
    for debug in [true, false] {
        let saved = save(json!({"debugLoggingEnabled": debug, mode: "regular"}));
        assert_eq!(saved["changedFields"], json!(["debugLoggingEnabled"]));
        // The row omits the key, but a window always receives it.
        assert_eq!(saved["current"]["settings"][mode], "regular");
    }
    assert_eq!(stored(), untouched);
    assert_eq!(read_by_the_build_before(mode, &stored()), Ok(()));

    let live = save(json!({ mode: "live" }));
    assert_eq!(live["changedFields"], json!([mode]));
    let mut expected = live["previous"]["settings"].clone();
    expected[mode] = json!("live");
    assert_eq!(live["current"]["settings"], expected);
    let mut row: serde_json::Value = serde_json::from_str(&untouched).unwrap();
    row[mode] = json!("live");
    assert_eq!(stored(), row.to_string());
    let refused = Err(format!("unknown field {mode}"));
    assert_eq!(read_by_the_build_before(mode, &stored()), refused);
    let marker: Option<String> = db
        .query_row(
            "SELECT max(value) FROM schema_meta WHERE key='transcription_source'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marker, None, "a mode is no evidence of a destination");

    for patch in [
        json!({ mode: "live" }),
        json!({"providerId": "elevenlabs-scribe-v3"}),
        json!({"providerId": "deepgram-nova-3"}),
        json!({"hostedFallback": {"model": LOCAL_MODEL}}),
        json!({"transcriptionSource": "local", "localModel": LOCAL_MODEL_Q8}),
        json!({"localModel": APPLE_MODEL, "appleSpeechLocale": "fr-CA"}),
        json!({"transcriptionSource": "hosted", "scribeKeepFillers": true}),
        json!({"providerId": "groq-whisper-turbo", "language": "es"}),
        json!({ other: "live" }),
        json!({ other: "regular" }),
    ] {
        let saved = save(patch.clone());
        assert_eq!(saved["current"]["settings"][mode], "live", "{patch}");
        let changed = saved["changedFields"].as_array().unwrap();
        assert!(!changed.contains(&json!(mode)), "{patch}");
    }
    let regular = save(json!({ mode: "regular" }));
    let mut before = regular["previous"]["settings"].clone();
    before[mode] = json!("regular");
    assert_eq!(regular["current"]["settings"], before);
    assert_eq!(read_by_the_build_before(mode, &stored()), Ok(()));
}

// Keep: the mode is no model choice. A row that still names Scribe v2 keeps that name.
#[test]
fn a_mode_does_not_accept_the_move_from_scribe_v2() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let row = row_0_5_2("elevenlabs-scribe-v2", json!({}), &["elevenlabs-scribe-v2"]);
    db.execute("UPDATE settings SET value_json=?1", [&row])
        .unwrap();
    for (key, mode, revision) in [
        ("scribeMode", "live", 0),
        ("scribeMode", "regular", 1),
        ("deepgramMode", "live", 2),
        ("deepgramMode", "regular", 3),
    ] {
        let patch = serde_json::from_value(json!({ key: mode })).unwrap();
        let update = storage.update_settings(revision, patch).unwrap();
        let settings = serde_json::to_value(&update.current.settings).unwrap();
        assert_eq!(settings[key], mode);
        assert_eq!(settings["movedFromScribeV2"], true);
        assert!(update.current.settings.provider_key_saved["elevenlabs-scribe-v2"]);
        assert_eq!(
            serde_json::to_value(&update.changed_fields).unwrap(),
            json!([key])
        );
        let stored: String = db
            .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
            .unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored["providerId"], "elevenlabs-scribe-v2", "{key} {mode}");
        assert_eq!(stored.get(key).is_some(), mode == "live");
    }
}

// Keep: a mode Echo cannot read is never guessed, because one of the two opens a connection.
#[test]
fn scribe_mode_refuses_unknown_empty_and_repeated_values() {
    a_mode_refuses_unknown_empty_and_repeated_values("scribeMode");
}

#[test]
fn deepgram_mode_refuses_unknown_empty_and_repeated_values() {
    a_mode_refuses_unknown_empty_and_repeated_values("deepgramMode");
}

fn a_mode_refuses_unknown_empty_and_repeated_values(key: &str) {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.sqlite3");
    let storage = initialized(&path);
    let live = serde_json::from_value(json!({ key: "live" })).unwrap();
    storage.update_settings(0, live).unwrap();
    let before = storage.read_settings().unwrap();
    let db = Connection::open(&path).unwrap();
    let original: String = db
        .query_row("SELECT value_json FROM settings", [], |row| row.get(0))
        .unwrap();
    let store = |raw: &str| {
        db.execute("UPDATE settings SET value_json=?1", [raw])
            .unwrap();
    };
    let live = format!(r#""{key}":"live""#);
    for invalid in [
        r#""mode":null"#,
        r#""mode":"""#,
        r#""mode":"Live""#,
        r#""mode":" live""#,
        r#""mode":"streaming""#,
        r#""mode":true"#,
        r#""mode":["live"]"#,
        r#""mode":{"live":null}"#,
        r#""mode":"regular","mode":"live""#,
        r#""mode":"live","mode":"regular""#,
        r#""mode":"live","mode":"live""#,
    ] {
        let invalid = invalid.replace("mode", key);
        let patch = serde_json::from_str::<SettingsPatch>(&format!("{{{invalid}}}"));
        assert!(patch.is_err(), "{invalid}");
        let damaged = original.replace(&live, &invalid);
        assert_ne!(damaged, original);
        store(&damaged);
        assert!(storage.read_settings().is_err(), "{invalid}");
        assert!(storage
            .update_settings(1, SettingsPatch::default())
            .is_err());
        assert!(EchoStorage::open(&path).unwrap().initialize().is_err());
        store(&original);
    }
    let regular: SettingsPatch = serde_json::from_value(json!({ key: "regular" })).unwrap();
    assert!(storage.update_settings(0, regular).is_err(), "stale");
    assert_eq!(storage.read_settings().unwrap(), before);
}

/// Saves `record` as a dictation whose text was `original` before AI Correction.
fn append_corrected(
    storage: &EchoStorage,
    record: TranscriptRecord,
    original: &str,
) -> StorageResult<HistoryMutation> {
    storage.corrected_transcript_writer(original.into(), None, None)(record)
}

/// The transcripts and the earlier texts in the database, orphans included.
fn saved_ids(db: &Connection) -> [Vec<String>; 2] {
    [
        "SELECT id FROM transcripts ORDER BY id",
        "SELECT transcript_id FROM transcript_originals ORDER BY transcript_id",
    ]
    .map(|sql| {
        let mut statement = db.prepare(sql).unwrap();
        let ids = statement.query_map([], |row| row.get(0)).unwrap();
        ids.map(Result::unwrap).collect()
    })
}

// Keep: the text before AI Correction and its entry are written together or not at all, under
// the same limits, and only the History page returns it.
#[test]
fn an_earlier_text_is_written_with_its_entry_or_not_at_all() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let row = |id: &str, hour: u32| transcript(id, &format!("9998-01-01T{hour:02}:00:00Z"));
    let none: [Vec<String>; 2] = Default::default();

    for refuse in [
        "BEFORE INSERT ON transcript_originals",
        "BEFORE INSERT ON transcripts",
        "BEFORE UPDATE ON history_meta",
    ] {
        db.execute_batch(&format!(
            "CREATE TRIGGER refuse {refuse} BEGIN SELECT RAISE(ABORT,'fixture'); END;"
        ))
        .unwrap();
        let refused = append_corrected(&storage, row("a", 1), "um hello");
        assert_eq!(refused.unwrap_err(), StorageError::Database, "{refuse}");
        db.execute_batch("DROP TRIGGER refuse").unwrap();
        assert_eq!(saved_ids(&db), none, "{refuse}");
    }
    let limit = "x".repeat(MAX_TRANSCRIPT_BYTES);
    let refused = append_corrected(&storage, row("a", 1), &format!("{limit}x"));
    assert_eq!(
        refused.unwrap_err(),
        StorageError::Validation("transcript.text")
    );
    assert_eq!(saved_ids(&db), none);
    let empty = storage.list_history(10, None).unwrap();
    assert_eq!((empty.revision, empty.total_count), (0, 0));

    append_corrected(&storage, row("largest", 1), &limit).unwrap();
    append_corrected(&storage, row("same", 2), "hello").unwrap();
    let saved = append_corrected(&storage, row("changed", 3), "um  hello\n").unwrap();
    append_corrected(&storage, row("spaces", 4), "hello ").unwrap();
    storage.append_transcript(row("plain", 5)).unwrap();
    assert_eq!(saved_ids(&db)[1], ["changed", "largest", "spaces"]);

    // Each page names the earlier texts of its own entries and of no others.
    let originals = |page: &HistoryPage| serde_json::to_value(page).unwrap()["originals"].clone();
    let first = storage.list_history(3, None).unwrap();
    assert_eq!(
        originals(&first),
        serde_json::json!({"changed": "um  hello\n", "spaces": "hello "})
    );
    let last = storage.list_history(3, first.next_cursor.clone()).unwrap();
    assert_eq!(originals(&last), serde_json::json!({ "largest": limit }));
    let newest = storage.list_history(1, None).unwrap();
    assert_eq!(newest.records[0].record.id, "plain");
    assert!(serde_json::to_value(newest)
        .unwrap()
        .get("originals")
        .is_none());

    // A delivery report changes the entry, not the earlier text, and returns none of it.
    let delivered = storage
        .update_transcript_delivery("changed", 1, "copied", None)
        .unwrap();
    let read = storage.get_transcript("changed").unwrap();
    assert_eq!(read, delivered.transcript);
    for reply in [
        serde_json::to_string(&saved).unwrap(),
        serde_json::to_string(&delivered).unwrap(),
        serde_json::to_string(&read).unwrap(),
        serde_json::to_string(&first.records).unwrap(),
    ] {
        assert!(reply.contains("hello") && !reply.contains("um "), "{reply}");
    }
    assert_eq!(
        originals(&storage.list_history(3, None).unwrap()),
        originals(&first)
    );
}

// Keep: no way to remove an entry leaves its usage or the user's earlier words behind, in a row
// or in the freed pages of the file. A damaged entry counts too, and so does an older build,
// which knows nothing of the tables and deletes with foreign keys on, as 0.3.2, 0.4.0 and 0.5.2
// do.
#[test]
fn an_earlier_text_leaves_the_database_with_its_entry() {
    const EARLIER: &str = "quibble before the correction";
    for removal in [
        "delete",
        "damaged delete",
        "clear",
        "retention purge",
        "retention at launch",
        "retention on list",
        "shorter retention",
        "older build",
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        for id in ["gone", "kept"] {
            let row = transcript(id, "9998-01-01T00:00:00Z");
            append_corrected(&storage, row, &format!("{EARLIER} {id}")).unwrap();
            insert_usage(&db, id);
        }
        assert_eq!(saved_ids(&db), [["gone", "kept"], ["gone", "kept"]]);
        let kept_usage = usage(&db, "kept");
        assert!(usage(&db, "gone").iter().all(|rows| !rows.is_empty()));
        let expire = |date: &str| {
            db.execute(
                "UPDATE transcripts SET created_at=?1 WHERE id='gone'",
                [date],
            )
            .unwrap();
        };
        let mut left = vec!["kept"];
        match removal {
            "delete" => drop(storage.delete_transcript("gone", 1).unwrap()),
            "damaged delete" => {
                db.execute_batch("UPDATE transcripts SET timings_json='{' WHERE id='gone'")
                    .unwrap();
                assert!(storage.list_history(10, None).is_err());
                storage.delete_transcript("gone", 1).unwrap();
            }
            "clear" => {
                storage.clear_history(2).unwrap();
                left.clear();
            }
            "retention purge" => {
                expire("9997-01-01T00:00:00Z");
                storage
                    .purge_history(Some(1), "9998-01-01T00:00:00Z")
                    .unwrap();
            }
            "retention at launch" => {
                expire("2000-01-01T00:00:00Z");
                initialized(&path);
            }
            "retention on list" => {
                expire("2000-01-01T00:00:00Z");
                assert!(storage.list_history(10, None).unwrap().purged);
            }
            "shorter retention" => {
                expire("2000-01-01T00:00:00Z");
                let days = PatchValue::Value(Some(7));
                let patch = SettingsPatch {
                    history_retention_days: days,
                    ..Default::default()
                };
                storage.update_settings(0, patch).unwrap();
            }
            "older build" => {
                let old = Connection::open(&path).unwrap();
                super::database::enable_secure_delete(&old).unwrap();
                old.pragma_update(None, "foreign_keys", true).unwrap();
                old.execute("DELETE FROM transcripts WHERE id='gone'", [])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(saved_ids(&db), [left.clone(), left.clone()], "{removal}");
        let page = storage.list_history(10, None).unwrap();
        assert_eq!(Vec::from_iter(page.originals.keys()), left, "{removal}");
        let kept_usage = if left.is_empty() {
            NO_USAGE
        } else {
            kept_usage
        };
        let assert_usage_left = |db: &Connection| {
            assert_eq!(usage(db, "gone"), NO_USAGE, "{removal}");
            assert_eq!(usage(db, "kept"), kept_usage, "{removal}");
            let mut orphans = db.prepare("PRAGMA foreign_key_check").unwrap();
            assert!(!orphans.exists([]).unwrap(), "{removal}");
        };
        assert_usage_left(&db);

        // The last connection folds the write-ahead log into the file.
        drop((db, storage));
        let bytes = std::fs::read(&path).unwrap();
        let holds = |id: &str| {
            let text = format!("{EARLIER} {id}");
            bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        };
        assert!(!holds("gone"), "{removal}");
        assert_eq!(holds("kept"), !left.is_empty(), "{removal}");

        // A new entry under the deleted ID starts without the old one's usage.
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        assert_usage_left(&db);
        let reused = transcript("gone", "9998-01-01T00:00:00Z");
        storage.append_transcript(reused).unwrap();
        assert_usage_left(&db);
    }
}

// Keep: a database from before the table opens with every entry, gains the table and stays at
// schema version 1, which is the only version an older build opens.
#[test]
fn a_database_without_earlier_texts_opens_and_keeps_its_entries() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let old = transcript("old", "9998-01-01T00:00:00Z");
    storage.append_transcript(old.clone()).unwrap();
    drop(storage);
    let db = Connection::open(&path).unwrap();
    db.execute_batch("DROP TABLE transcript_originals").unwrap();

    let storage = initialized(&path);
    let page = storage.list_history(10, None).unwrap();
    assert_eq!(page.records[0].record, old);
    assert!(page.originals.is_empty());
    append_corrected(&storage, transcript("new", "9998-01-02T00:00:00Z"), "um").unwrap();
    assert_eq!(saved_ids(&db), [vec!["new", "old"], vec!["new"]]);
    drop(storage);
    let page = initialized(&path).list_history(10, None).unwrap();
    assert_eq!(page.originals, [("new".into(), "um".into())].into());
    let version: String = db
        .query_row(
            "SELECT value FROM schema_meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, "1");
}
