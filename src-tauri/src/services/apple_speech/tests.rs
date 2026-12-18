use super::*;
use crate::storage::{test_support::initialized, SettingsPatch};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

struct Fixture {
    speech: AppleSpeech,
    storage: EchoStorage,
    engine: Supervisor,
    path: PathBuf,
    root: tempfile::TempDir,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root
            .path()
            .canonicalize()
            .unwrap()
            .join("echo-apple-speech");
        fs::write(&path, include_bytes!("synthetic.py")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join("mode"), mode).unwrap();
        let storage = initialized(&root.path().join("settings"));
        Self {
            speech: AppleSpeech::fixture(path.clone(), true),
            storage,
            engine: Supervisor::default(),
            path,
            root,
        }
    }

    fn read(&self) -> Snapshot {
        self.speech.read(&self.storage).unwrap()
    }

    fn approve(&self, status: &Snapshot) -> Approval {
        Approval {
            locale: "en-GB".to_owned(),
            generation: status.generation.clone().unwrap(),
            revision: status.revision.unwrap(),
        }
    }

    fn install(&self, status: &Snapshot) -> Result<Snapshot> {
        self.speech
            .install(self.approve(status), &self.storage, &self.engine, |_| {})
    }

    fn trace(&self) -> Vec<(String, i32)> {
        fs::read_to_string(self.root.path().join("trace"))
            .unwrap_or_default()
            .lines()
            .filter_map(|row| {
                let (name, pid) = row.split_once(' ')?;
                Some((name.to_owned(), pid.parse().ok()?))
            })
            .collect()
    }

    fn assert_trace(&self, expected: &str) {
        let trace = self.trace();
        assert_eq!(
            trace.iter().map(|(op, _)| op.as_str()).collect::<String>(),
            expected
        );
        for (_, pid) in trace {
            reaped(pid);
        }
    }

    fn wait(&self, request: &str) {
        let start = Instant::now();
        while !self.trace().iter().any(|(op, _)| op == request) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "missing {request}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn resume(&self) {
        fs::write(self.root.path().join("continue"), []).unwrap();
    }
}

pub(super) fn reaped(pid: i32) {
    assert_eq!(
        // SAFETY: only query the child's recorded pid, never a process group.
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn no_launch_probe_and_no_install_for_unsupported_missing_or_replaced_helpers() {
    let f = Fixture::new("success");
    let unsupported = AppleSpeech::fixture(f.path.clone(), false);
    assert_eq!(
        unsupported.read(&f.storage).unwrap().availability,
        "unsupported"
    );
    let missing = f.root.path().join("missing");
    assert_eq!(
        AppleSpeech::fixture(missing.clone(), true)
            .read(&f.storage)
            .unwrap()
            .availability,
        "unavailable"
    );
    std::os::unix::fs::symlink(&f.path, &missing).unwrap();
    assert_eq!(
        AppleSpeech::fixture(missing, true)
            .read(&f.storage)
            .unwrap()
            .availability,
        "unavailable"
    );
    f.assert_trace("");
    let before = f.read();
    fs::set_permissions(&f.path, fs::Permissions::from_mode(0o755)).unwrap();
    let after = f.install(&before).unwrap();
    assert_eq!(after.availability, "unavailable");
    assert!(after.generation.is_none());
    f.assert_trace("4");
}

#[test]
fn malformed_frames_and_unsuccessful_exits_never_authorize() {
    for mode in [
        "version",
        "duplicate",
        "unordered",
        "invalid",
        "unknown-state",
        "partial",
        "oversize",
        "truncated",
        "extra",
        "wrong-op",
        "bad-exit",
        "hang-exit",
        "unavailable",
    ] {
        let f = Fixture::new(mode);
        let status = f.read();
        assert_ne!(status.availability, "available", "{mode}");
        assert!(status.locales.is_empty() && status.generation.is_none());
        f.assert_trace("4");
    }
}

#[test]
fn approval_requires_idle_exact_supported_locale_and_current_settings_and_inventory() {
    let f = Fixture::new("success");
    let old = f.read();
    let current = f.read();
    assert!(f.install(&old).is_err());
    for locale in ["en", "EN-GB", "en-US", "fr-FR", "es-ES", "en_GB", "en-GB\0"] {
        let mut approval = f.approve(&current);
        approval.locale = locale.into();
        assert!(f
            .speech
            .install(approval, &f.storage, &f.engine, |_| {})
            .is_err());
    }
    let busy = f.engine.admit(None).unwrap();
    assert!(f.install(&current).is_err());
    drop(busy);
    f.storage
        .update_settings(0, SettingsPatch::default())
        .unwrap();
    assert!(f.install(&current).is_err());
    let mut rebased = f.approve(&current);
    rebased.revision = 1;
    assert!(f
        .speech
        .install(rebased, &f.storage, &f.engine, |_| {})
        .is_err());
    let fresh = f.read();
    f.speech.owner_gone();
    assert!(f.install(&fresh).is_err());
    f.assert_trace("444");
}

#[test]
fn recheck_revision_and_admission_after_passive_status_before_writing_install() {
    for change in ["settings", "capture", "cancel", "owner"] {
        let f = Fixture::new("pause-status");
        let before = f.read();
        thread::scope(|scope| {
            let worker = scope.spawn(|| f.install(&before));
            f.wait("5");
            let mut busy = None;
            match change {
                "settings" => {
                    f.storage
                        .update_settings(0, SettingsPatch::default())
                        .unwrap();
                }
                "capture" => busy = Some(f.engine.admit(None).unwrap()),
                "cancel" => {
                    f.speech
                        .cancel(&f.read().operation.unwrap().operation_id)
                        .unwrap();
                }
                _ => f.speech.owner_gone(),
            }
            f.resume();
            let after = worker.join().unwrap().unwrap();
            assert!(matches!(after.outcome, Some("refused" | "cancelled")));
            assert_ne!(before.generation, after.generation);
            drop(busy);
        });
        f.assert_trace("454");
    }
}

#[test]
fn install_waits_for_unrelated_storage_use_then_checks_approval() {
    let f = Fixture::new("contended");
    let before = f.read();
    thread::scope(|scope| {
        let worker = scope.spawn(|| f.install(&before));
        f.wait("5");
        f.storage
            .with_settings_revision(before.revision.unwrap(), || {
                f.resume();
                f.wait("waiting");
                assert!(!f.trace().iter().any(|(name, _)| name == "6"));
            })
            .unwrap();
        let after = worker.join().unwrap().unwrap();
        assert_eq!(after.outcome, Some("installed"));
        assert_eq!(after.revision, before.revision);
    });
    f.assert_trace("45waiting64");
}

#[test]
fn unchanged_revision_cannot_authorize_with_invalid_settings() {
    let f = Fixture::new("pause-status");
    let before = f.read();
    thread::scope(|scope| {
        let worker = scope.spawn(|| f.install(&before));
        f.wait("5");
        // Corrupt the source evidence without touching the approved revision.
        rusqlite::Connection::open(f.root.path().join("settings"))
            .unwrap()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES('transcription_source','1')",
                [],
            )
            .unwrap();
        f.resume();
        let after = worker.join().unwrap().unwrap();
        assert_eq!(after.outcome, Some("refused"));
        assert!(after.generation.is_none());
    });
    f.assert_trace("454");
}

#[test]
fn fresh_inventory_controls_readiness_even_after_completion_or_lost_reply() {
    for (mode, outcome, state, trace) in [
        ("success", "installed", "installed", "4564"),
        ("changed", "refused", "downloading", "454"),
        ("evicted", "failed", "supported", "4564"),
        ("lost", "failed", "installed", "4564"),
        ("failure", "failed", "downloading", "4564"),
        ("full", "full", "supported", "4564"),
    ] {
        let f = Fixture::new(mode);
        let saved = f.storage.read_settings().unwrap();
        let before = f.read();
        let mut events = vec![];
        let after = f
            .speech
            .install(f.approve(&before), &f.storage, &f.engine, |snapshot| {
                assert_eq!(f.read().sequence, snapshot.sequence);
                events.push(snapshot);
            })
            .unwrap();
        assert_eq!(after.outcome, Some(outcome), "{mode}");
        assert_eq!(after.locales["en-GB"], state);
        assert_eq!(after.locales["en-US"], "installed");
        assert_eq!(events[0].operation.as_ref().unwrap().phase, "installing");
        assert_eq!(events[1].operation.as_ref().unwrap().phase, "refreshing");
        assert!(
            before.sequence < events[0].sequence
                && events[0].sequence < events[1].sequence
                && events[1].sequence < after.sequence
        );
        assert!(f.install(&before).is_err());
        assert_eq!(saved, f.storage.read_settings().unwrap());
        f.assert_trace(trace);
    }
}

#[test]
fn cancellation_survives_remount_and_completion_may_win() {
    for (mode, result, state) in [
        ("cancel", "cancelled", "installed"),
        ("completion", "installed", "installed"),
        ("ignore", "failed", "supported"),
    ] {
        let f = Fixture::new(mode);
        let before = f.read();
        thread::scope(|scope| {
            let worker = scope.spawn(|| f.install(&before));
            f.wait("6");
            let current = f.read();
            let id = current.operation.unwrap().operation_id;
            assert!(f.install(&before).is_err());
            let capture = f.engine.admit(None).unwrap();
            assert!(f.speech.cancel("stale").is_err());
            if mode == "ignore" {
                f.speech.owner_gone();
            } else {
                let cancelling = f.speech.cancel(&id).unwrap();
                assert!(current.sequence < cancelling.sequence);
                assert_eq!(cancelling.operation.unwrap().phase, "cancelling");
            }
            assert!(f.speech.cancel(&id).is_err());
            let after = worker.join().unwrap().unwrap();
            assert_eq!(after.outcome, Some(result));
            assert_eq!(after.locales["en-GB"], state);
            assert!(after.operation.is_none());
            assert!(f.speech.cancel(&id).is_err());
            drop(capture);
        });
        f.assert_trace("45674");
    }
}

#[test]
fn destroyed_dashboard_cannot_publish_late_inventory_to_its_successor() {
    let f = Fixture::new("pause-read");
    thread::scope(|scope| {
        let old = scope.spawn(|| f.speech.read(&f.storage));
        f.wait("4");
        f.speech.owner_gone();
        assert!(old.join().unwrap().is_err());
        f.assert_trace("4");
        f.resume();
        assert!(f.read().generation.is_some());
        f.assert_trace("44");
    });
}

#[test]
fn concurrent_reads_share_one_probe() {
    let f = Fixture::new("pause-read");
    thread::scope(|scope| {
        let first = scope.spawn(|| f.read());
        f.wait("4");
        let second = scope.spawn(|| f.read());
        thread::sleep(Duration::from_millis(50));
        f.resume();
        assert_eq!(
            first.join().unwrap().generation,
            second.join().unwrap().generation
        );
    });
    f.assert_trace("4");
}

#[test]
fn shutdown_reaps_blocked_inventory_and_install_and_excludes_restarts() {
    for mode in ["blocked", "cancel"] {
        let f = Fixture::new(mode);
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                if mode == "blocked" {
                    f.speech.read(&f.storage)
                } else {
                    f.install(&f.read())
                }
            });
            f.wait(if mode == "blocked" { "blocked" } else { "6" });
            f.speech.shutdown();
            f.assert_trace(if mode == "blocked" { "blocked" } else { "456" });
            assert!(worker.join().unwrap().is_err());
            assert!(f.speech.read(&f.storage).is_err());
        });
    }
}

#[test]
#[ignore = "session-only passive catalog, supplied trusted sibling"]
fn supplied_helper_inventory() {
    let path = PathBuf::from(std::env::var_os("ECHO_TEST_APPLE_SPEECH").unwrap());
    assert!(path.is_absolute() && path.file_name().unwrap() == "echo-apple-speech");
    let speech = AppleSpeech::fixture(path, process::platform_supported());
    let catalog = speech.catalog(None).unwrap();
    println!(
        "catalog rows={}, en-US={:?}",
        catalog.len(),
        catalog.get("en-US")
    );
    assert_eq!(catalog.get("en-US"), Some(&"installed"));
}

#[test]
fn dashboard_can_cancel_after_the_requester_drops_its_future() {
    use crate::commands::apple_speech::{
        cancel_apple_speech_install, get_apple_speech_status, install_apple_speech,
    };
    use crate::services::local_models::LocalModels;
    use std::sync::Arc;
    use tauri::{
        test::{mock_builder, mock_context, noop_assets},
        Listener,
    };

    let f = Fixture::new("cancel");
    let app = mock_builder()
        .manage(AppleSpeech::fixture(f.path.clone(), true))
        .manage(initialized(&f.root.path().join("dashboard")))
        .manage(Arc::new(LocalModels::new(f.root.path().into())))
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
        .build()
        .unwrap();
    let (send, events) = std::sync::mpsc::channel();
    app.listen_any("echo-apple-speech-status", move |event| {
        let _ = send.send(serde_json::from_str::<serde_json::Value>(event.payload()).unwrap());
    });
    tauri::async_runtime::block_on(async {
        let first = get_apple_speech_status(window.clone()).await.unwrap();
        let request =
            tauri::async_runtime::spawn(install_apple_speech(window.clone(), f.approve(&first)));
        f.wait("6");
        request.abort();
        let current = get_apple_speech_status(window.clone()).await.unwrap();
        let id = current.operation.unwrap().operation_id;
        let cancelling = cancel_apple_speech_install(window, id).unwrap();
        assert_eq!(cancelling.operation.unwrap().phase, "cancelling");
    });
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap();
        if event["outcome"] == "cancelled" {
            assert_eq!(event["locales"]["en-GB"], "installed");
            break;
        }
    }
    f.assert_trace("45674");
    crate::app_setup::shutdown_application(app.handle());
}
