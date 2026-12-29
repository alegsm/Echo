//! A recording sent in pieces belongs to the key that was saved when it started, from the settings
//! read at the start to the last upload. The provider, the store and the local model are fakes.
use super::*;
use crate::commands::audio_capture::OnceFrozen;
use crate::services::credentials::FindOutcome;
use crate::storage::KeyStatus;

/// The app with or without a local fallback, which answers "hosted sample" to every piece.
fn fixture(fallback: bool) -> Fixture {
    let f = Fixture::new(words("hosted sample"));
    if !fallback {
        f.patch(json!({"hostedFallback": null}));
    }
    f.app.manage(OnceFrozen::default());
    f
}

/// Forgets that the key is saved. The store still has it, as after a lost settings file.
fn forget_marker(app: &tauri::AppHandle<MockRuntime>) {
    let storage = app.state::<EchoStorage>();
    let forgotten = storage.set_provider_key_saved(HOSTED.account(), false);
    assert!(forgotten.unwrap().is_some());
}

/// The user presses Find saved key.
fn find(app: &tauri::AppHandle<MockRuntime>) {
    let service = app.state::<CredentialService>();
    let found = service.find(&app.state::<EchoStorage>(), HOSTED, |_| {});
    assert_eq!(found, Ok(FindOutcome::Found));
}

fn remove(app: &tauri::AppHandle<MockRuntime>) {
    let service = app.state::<CredentialService>();
    let storage = app.state::<EchoStorage>();
    service.remove(&storage, HOSTED, |_| {}).unwrap();
}

fn refuse(app: &tauri::AppHandle<MockRuntime>) {
    let service = app.state::<CredentialService>();
    let key = service.resolve(&app.state::<EchoStorage>(), HOSTED, |_| {});
    assert!(key.unwrap().refuse(|refused| {
        use crate::commands::stt::settings::record_key_status;
        assert!(record_key_status(app, refused, KeyStatus::Invalid));
    }));
}

/// The recording ended with the missing-key error, and nothing of it was shown, saved or kept.
fn check_refused(f: &Fixture, id: &str, result: Result<TranscribeArtifactResult, SttJobError>) {
    let Err(error) = result else {
        panic!("{id}: a text instead of an error");
    };
    assert_eq!(
        json!(error),
        json!({
            "code": "missing_provider_key", "stage": "credential", "retryable": false,
            "message": "Add and verify an API key for the selected provider before recording.",
        }),
        "{id}"
    );
    assert_eq!(f.states(id), ["transcribing", "failed"], "{id}");
    assert!(f.partials.lock().unwrap().is_empty(), "{id}: a preview");
    assert_eq!((f.kept(), f.history()), (0, 0), "{id}");
    assert_eq!(f.helper.counts(), (0, 0, 0), "{id}");
}

// Keep: the button that finds a saved key must not decide where a recording goes that already
// runs. The same holds for every other change of the key before the first upload. The next
// recording may use whatever is saved then.
#[test]
fn a_key_changed_after_the_start_never_gets_the_recording_and_serves_the_next_one() {
    tauri::async_runtime::block_on(async {
        for change in [
            "found",
            "removed and found",
            "replaced",
            "removed",
            "refused",
        ] {
            for fallback in FALLBACKS {
                for pieces in [1, 3] {
                    let case = format!("{change}, fallback {fallback}, {pieces} pieces");
                    let f = fixture(fallback);
                    let app = f.app.handle().clone();
                    if change == "found" {
                        forget_marker(&app);
                    }
                    let act = move || match change {
                        "found" => find(&app),
                        "removed and found" => {
                            forget_marker(&app);
                            find(&app);
                        }
                        "replaced" => save_key(&app, "synthetic-2"),
                        "removed" => remove(&app),
                        _ => refuse(&app),
                    };
                    *f.app.state::<OnceFrozen>().0.lock().unwrap() = Some(Box::new(act));
                    let session = f.start("first").await;
                    f.store.reset_calls();
                    for _ in 1..pieces {
                        f.speak();
                    }
                    f.feed(&[0.2; 16_000]);
                    let request = f.stop("first", session);
                    let result = f.execute(&request).await;
                    assert!(f.server.keys().is_empty(), "{case}: sent to another key");
                    assert!(f.store.calls().is_empty(), "{case}: a key was read");
                    if fallback {
                        let text = vec!["we all heard replaced"; pieces].join(" ");
                        f.check_local(&request, &result.unwrap(), &text);
                        assert_eq!(f.helper.counts(), (1, pieces, 1), "{case}");
                        assert_eq!(f.states("first"), FINISHED, "{case}");
                    } else {
                        check_refused(&f, "first", result);
                    }

                    if matches!(change, "removed" | "refused") {
                        f.save_key("synthetic-3");
                    }
                    let (request, result) = f.dictate("second").await;
                    let result = result.unwrap();
                    assert_eq!(result.transcript.text, "hosted replaced", "{case}");
                    f.check_one_delivery(&request, &result);
                    let saved = match change {
                        "found" | "removed and found" => "synthetic-1",
                        "replaced" => "synthetic-2",
                        _ => "synthetic-3",
                    };
                    assert_eq!(f.server.keys(), [saved], "{case}");
                }
            }
        }
    });
}

// Keep: Echo learns only from its own read that another program replaced the key. The read of a
// recording must not hand out the key it found instead.
#[test]
fn a_key_that_another_program_replaced_is_not_sent_by_the_recording_that_finds_it() {
    tauri::async_runtime::block_on(async {
        for fallback in FALLBACKS {
            let f = fixture(fallback);
            let (_, known) = f.dictate("known").await;
            assert_eq!(known.unwrap().transcript.text, "hosted replaced");
            f.app
                .state::<TranscriptionJobs>()
                .complete_delivery("overlay", "known")
                .unwrap();
            f.store.overwrite_keys("synthetic-2");
            f.partials.lock().unwrap().clear();
            f.store.reset_calls();
            let (_, result) = f.dictate("finds").await;
            assert_eq!(f.server.keys(), ["synthetic-1"], "fallback {fallback}");
            assert_eq!(f.store.calls(), ["construct", "read"]);
            if fallback {
                assert_eq!(result.unwrap().transcript.text, "we all heard replaced");
            } else {
                let code = result.err().map(|error| error.code);
                assert_eq!(code, Some(SttJobErrorCode::MissingProviderKey));
                assert!(f.partials.lock().unwrap().is_empty());
                assert_eq!((f.kept(), f.history()), (0, 1));
            }
            let (_, next) = f.dictate("next").await;
            assert_eq!(next.unwrap().transcript.text, "hosted replaced");
            assert_eq!(f.server.keys(), ["synthetic-1", "synthetic-2"]);
        }
    });
}

// Keep: speech the provider had before the key changed belongs to the user. An answer that was
// already on its way counts too, and only what comes later stays out.
#[test]
fn speech_sent_before_the_key_changed_is_kept_and_nothing_follows_it() {
    tauri::async_runtime::block_on(async {
        let f = fixture(false);
        let app = f.app.handle().clone();
        f.server.before_reply(move || save_key(&app, "synthetic-2"));
        let session = f.start("first").await;
        f.speak();
        wait_until(|| f.preview() == ["hosted replaced"]).await;
        f.store.reset_calls();
        f.speak();
        wait_until(|| f.preview().len() == 2).await;
        let request = f.stop("first", session);
        let result = f.execute(&request).await.unwrap();
        assert_eq!(
            result.transcript.text,
            "hosted replaced [Transcription gap]"
        );
        assert_eq!(
            result.transcript.error_code.as_deref(),
            Some("provider_failed")
        );
        assert_eq!(f.states("first"), ["transcribing", "completed"]);
        assert_eq!(f.server.keys(), ["synthetic-1"]);
        assert!(f.store.calls().is_empty(), "another key was read");
        assert_ne!(f.key_status().as_deref(), Some("valid"));
        f.check_one_delivery(&request, &result);
        assert_eq!(f.history(), 1);
    });
}

// Keep: the user can take up to a minute to recover an interrupted recording, and may change the
// key meanwhile. The recording still belongs to the key it started with.
#[test]
fn an_interrupted_recording_resumes_only_with_the_key_it_started_with() {
    tauri::async_runtime::block_on(async {
        for changed in [false, true] {
            let f = fixture(false);
            let session_id = f.start("first").await;
            f.feed(&[0.2; 16_000]);
            f.input
                .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
            let stop = StopCapture {
                owner: owner("overlay"),
                intent_id: "first".into(),
                session_id,
            };
            let meta = f.capture.stop(stop).unwrap();
            let offer = f.app.state::<CaptureDictations>().offer(&meta).unwrap();
            if changed {
                forget_marker(f.app.handle());
                find(f.app.handle());
            }
            let request = TranscribeArtifactRequest {
                artifact_id: meta.artifact_id,
                intent_id: meta.intent_id,
                session_id: meta.session_id,
            };
            let action = InterruptionAction::Recover;
            let app = f.app.handle();
            let result =
                interrupted_action(app, &owner("overlay"), request, &offer.token, action).await;
            if changed {
                assert!(f.server.keys().is_empty(), "sent to the key found since");
                check_refused(&f, "first", result.map(Option::unwrap));
            } else {
                let result = result.unwrap().unwrap();
                assert_eq!(result.transcript.text, "hosted replaced");
                assert_eq!(f.server.keys(), ["synthetic-1"]);
            }
        }
    });
}

// Keep: the settings and the key they name are one observation. A key removed and saved again
// between the two would otherwise pass for the one the recording started with.
#[test]
fn no_key_change_lands_between_the_settings_of_a_recording_and_the_note_of_their_key() {
    use crate::commands::stt::segments::key_at_start;
    let f = fixture(false);
    let (changed, done) = std::sync::mpsc::channel();
    let (saved, change) = f
        .app
        .state::<EchoStorage>()
        .read_settings_with(|settings| {
            let app = f.app.handle().clone();
            let change = std::thread::spawn(move || {
                remove(&app);
                save_key(&app, "synthetic-2");
                changed.send(()).unwrap();
            });
            let landed = done.recv_timeout(Duration::from_millis(100));
            assert!(landed.is_err(), "a change landed after the settings");
            (key_at_start(f.app.handle(), settings), change)
        })
        .unwrap()
        .1;
    change.join().unwrap();
    let service = f.app.state::<CredentialService>();
    assert!(!service.polish.is_current(saved.expect("a saved key")));
}
