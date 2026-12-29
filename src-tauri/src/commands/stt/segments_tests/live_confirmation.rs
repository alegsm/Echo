//! Which key presses let a live recording leave this device. The overlay decides, and until it
//! has confirmed the recording over its own command nothing of it is sent.
use super::live::{deliver, finish, next, until, End, Fixture, KEY, SECOND};
use super::*;
use crate::audio::{
    tests::fixtures::owner, CancelCapture, CaptureError, CaptureErrorCode, CapturePhase,
    StopCapture,
};
use crate::commands::audio_capture::{
    cancel_marking_recopy, start_pressed_capture, start_undecided_capture,
};
use crate::commands::stt::{pipeline, TranscribeArtifactRequest, TranscribeArtifactResult};
use crate::platform::RepeatFocus;
use crate::services::credentials::CredentialService;
use crate::services::dictation::corrections::HostedAnswer;
use crate::services::dictation::live::tests::harness::{
    run, settle, tick, Peer, Protocol, CHUNK, PROTOCOLS,
};
use crate::services::dictation::live::LIVE_DRAIN_TIMEOUT;
use crate::services::dictation::{AcceptDraft, DispatchGate};
use crate::services::polish::{Action, HostedFixture, HostedModel, HostedReply};
use crate::services::repeat_paste::{Epoch, FirstPress, RepeatPaste};
use crate::services::runtime::EchoRuntime;
use crate::services::transcription_jobs::MAX_ACTIVE_JOBS;
use crate::storage::EchoStorage;
use futures_util::{future::join, FutureExt, StreamExt};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use tauri::test::{get_ipc_response, MockRuntime};
use tauri::{Listener, Manager};
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

type Heard<'a> =
    Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + 'a>>;

/// The last moment at which a second press still repeats the last text.
const GESTURE: Duration = Duration::from_millis(500);

type Window = tauri::WebviewWindow<MockRuntime>;

impl Fixture {
    /// A key press that may still become a repeat gesture.
    pub async fn press(&self, id: &str) -> String {
        let started = start_undecided_capture(&self.overlay, id, async |_, _| Ok(())).await;
        started.unwrap().session_id
    }

    pub async fn confirm(&self, id: &str, session: &str) -> Result<Value, Value> {
        let request = json!({ "intentId": id, "sessionId": session });
        confirm_from(&self.overlay, json!({ "request": request })).await
    }

    /// What the second press of a gesture does to the capture of the first.
    pub fn retire(&self, id: &str, session: &str) -> Result<(), CaptureError> {
        let runtime = self.app.state::<EchoRuntime>();
        cancel_marking_recopy(
            &runtime,
            &self.capture,
            None,
            cancel(id, session, "recopy_gesture"),
            || true,
        )
    }

    /// Whether the second press of the gesture that started this recording may repeat.
    fn claims_repeat(&self, id: &str, session: &str) -> bool {
        let service = self.app.state::<RepeatPaste>();
        let claim = service.claim(
            &self.capture,
            (id, Some(session)),
            None,
            // The clock of this file stands still, and that of a key press does not.
            std::time::Instant::now(),
        );
        claim.is_some_and(|claim| claim.grant.is_ok())
    }

    /// Nothing of `id` left this device, and it holds neither a job nor a place for one.
    pub async fn assert_withheld(&self, id: &str) {
        settle().await;
        self.assert_untouched();
        assert!(self.states(id).is_empty(), "a job was admitted");
        let place = |_| self.jobs().inner().provider_permit().now_or_never();
        let places: Option<Vec<_>> = (0..MAX_ACTIVE_JOBS).map(place).collect();
        assert!(places.is_some(), "a provider permit was taken");
    }

    fn history_file(&self) -> std::path::PathBuf {
        let storage = self.app.state::<EchoStorage>();
        let db = storage.lock().unwrap();
        db.path().unwrap().into()
    }

    /// History has one attempt for each of `purposes` for the entry `id`, and its `original`.
    fn check_drafted(&self, id: &str, purposes: &[&str], original: Option<&str>) {
        let db = self.history_file();
        assert_eq!(saved_corrections(&db, id)[0], "attempted complete");
        check_drafted(&db, id, purposes, original);
    }

    /// The text that History has for `result` is pasted once, and no other text is. With
    /// `is_superseded` the user starts the next recording while the paste waits. Answers whether it was
    /// pasted.
    async fn check_pasted(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        other: &str,
        is_superseded: bool,
    ) -> bool {
        let proof = Fixture::proof(request, result);
        let storage = self.app.state::<EchoStorage>();
        let saved = storage.get_transcript(&result.transcript.id).unwrap();
        let text = &saved.expect("the text is in History").record.text;
        assert_eq!(*text, result.transcript.text);
        let claim =
            |text: &str| (self.jobs()).claim_delivery("overlay", &proof, text, (true, true));
        assert!(claim(other).is_none(), "another text can be pasted");
        let first = claim(text).expect("the saved text can be pasted");
        assert!(claim(text).is_none(), "it can be pasted twice");
        let (outcome, calls) = deliver(first, text.clone(), async {
            if is_superseded {
                self.press("next").await;
            }
        })
        .await;
        assert!(claim(text).is_none(), "it can be pasted again");
        let published = format!("publish {text}");
        let calls = Vec::from_iter(calls.iter().map(String::as_str));
        assert_eq!(calls[..2], ["snapshot", &published]);
        let is_pasted = outcome == Ok(true);
        assert_eq!(calls[2..] == ["paste", "restore"], is_pasted);
        assert_eq!(calls[2..] == ["restore"], !is_pasted);
        is_pasted
    }

    async fn check_gone(&self) {
        until(|| self.dictations().entries.lock().unwrap().is_empty()).await;
        until(|| self.capture.snapshot().unwrap().artifact_count == 0).await;
        assert_eq!(self.history(), 0);
    }
}

fn cancel(id: &str, session: &str, reason: &'static str) -> CancelCapture {
    CancelCapture {
        owner: owner("overlay"),
        intent_id: id.into(),
        session_id: Some(session.into()),
        reason,
    }
}

fn window(f: &Fixture, label: &str) -> Window {
    tauri::WebviewWindowBuilder::new(&f.app, label, Default::default())
        .build()
        .unwrap()
}

/// Calls the command like the renderer of `window` does.
async fn confirm_from(window: &Window, body: Value) -> Result<Value, Value> {
    call(window, "confirm_live_dictation", body).await
}

async fn call(window: &Window, cmd: &str, body: Value) -> Result<Value, Value> {
    let request = tauri::webview::InvokeRequest {
        cmd: cmd.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        }
        .parse()
        .unwrap(),
        body: tauri::ipc::InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: tauri::test::INVOKE_KEY.into(),
    };
    let window = window.clone();
    let answer = tokio::task::spawn_blocking(move || get_ipc_response(&window, request));
    answer
        .await
        .unwrap()
        .map(|body| body.deserialize().unwrap())
}

/// Presses the key with Paste last text on, and returns whether its arm still holds.
pub(super) async fn press_armed(f: &Fixture, id: &str) -> (String, Arc<AtomicBool>) {
    let app = f.app.handle();
    // Another test of this process may be delivering a text right now.
    let mut epoch = None;
    until(|| {
        epoch = Epoch::read(app);
        epoch.is_some()
    })
    .await;
    let mut held = None;
    let first = FirstPress {
        // The clock of this file stands still, and that of a key press does not.
        edge: std::time::Instant::now(),
        epoch,
        observe: Box::new(|_, live| {
            held = Some(live);
            RepeatFocus::simulated(true, true, || true)
        }),
    };
    let started = start_pressed_capture(&f.overlay, id, Some(first), async |_, _| Ok(())).await;
    let session = started.unwrap().session_id;
    let held = held.expect("the gesture is armed");
    assert!(held.load(Ordering::Acquire));
    (session, held)
}

fn armed_fixture(protocol: Protocol) -> Fixture {
    Fixture::with(protocol, true, |app| {
        app.manage(RepeatPaste::default());
    })
}

// Keep: a repeat gesture records from its first press, and nobody hears that recording. A second
// press that repeats nothing, because Echo is busy, ends the same way.
#[test]
fn a_repeat_gesture_never_sends_what_its_first_press_recorded() {
    for blocked in [false, true] {
        run(async {
            let f = armed_fixture(Protocol::Json);
            let work = || f.dictations().idle_epoch(&f.jobs());
            let before = work();
            assert!(before.is_some());
            let (session, _) = press_armed(&f, "one").await;
            f.speak(SECOND / 2);
            tick(GESTURE).await;
            f.assert_withheld("one").await;
            if blocked {
                f.app.state::<RepeatPaste>().revoke(Some("one"));
            } else {
                let is_armed = f.claims_repeat("one", &session);
                assert!(is_armed, "the repeat was not armed");
            }
            f.retire("one", &session).unwrap();
            f.confirm("one", &session).await.unwrap_err();
            f.check_gone().await;
            tick(Duration::from_secs(20)).await;
            f.assert_withheld("one").await;
            assert_eq!(work(), before, "it counts as work");
        });
    }
}

// Keep: the microphone starts with the key press and the network only with the decision. The
// provider then hears one stream that starts with the first sample.
#[test]
fn a_confirmed_recording_is_sent_once_and_from_its_first_sample() {
    for protocol in PROTOCOLS {
        for changed in [false, true] {
            run(async {
                let f = armed_fixture(protocol);
                let pressed = tokio::time::Instant::now();
                let (session, armed) = press_armed(&f, "one").await;
                assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Recording);
                assert_eq!(pressed.elapsed(), Duration::ZERO, "the capture waited");
                f.speak(SECOND / 2);
                tick(GESTURE + Duration::from_millis(1)).await;
                if changed {
                    // Settings are those of the key press.
                    f.patch(json!({ "transcriptionSource": "local" }));
                }
                f.assert_withheld("one").await;
                f.confirm("one", &session).await.unwrap();
                assert!(!armed.load(Ordering::Acquire), "it can still repeat");
                let upgrade = f.provider.accept().await;
                assert_eq!(pressed.elapsed(), GESTURE + Duration::from_millis(1));
                assert_eq!(f.store.calls(), ["construct", "read"]);
                assert!(upgrade.head.contains(KEY), "another key was sent");
                let mut peer = upgrade.complete(protocol).await;
                f.speak(SECOND / 2);
                let request = f.stop("one", &session);
                let release = f.release(&request);
                let heard = peer.audio(10).await;
                assert!((6_553..=6_554).contains(&heard[0]));
                assert!(heard.len() == 10 * CHUNK && !heard.contains(&0));
                finish(&mut peer, 0, "una muestra").await;
                let result = release.await.unwrap().unwrap();
                f.check_saved(&request, &result, "una sustituto");
                assert_eq!(f.states("one"), ["transcribing", "completed"]);
            });
        }
    }
}

// Keep: the drain time after a stop is the only time a quick press has. The decision that the
// stop itself makes must not take any of it.
#[test]
fn a_press_that_is_confirmed_by_its_stop_is_transcribed_within_the_drain() {
    for protocol in PROTOCOLS {
        run(async {
            let f = Fixture::new(protocol);
            let session = f.press("one").await;
            f.speak(SECOND / 5);
            tick(Duration::from_millis(200)).await;
            f.assert_withheld("one").await;
            let stopped = tokio::time::Instant::now();
            f.confirm("one", &session).await.unwrap();
            // The capture is complete before the dictation had a turn.
            let request = f.stop("one", &session);
            let release = f.release(&request);
            let mut peer = f.connect().await;
            assert_eq!(peer.audio(2).await.len(), 2 * CHUNK);
            finish(&mut peer, 0, "breve muestra").await;
            let result = release.await.unwrap().unwrap();
            assert!(stopped.elapsed() < LIVE_DRAIN_TIMEOUT);
            f.check_saved(&request, &result, "breve sustituto");
        });
    }
}

// Keep: only the overlay may let a recording go, only the one it means, and only once.
#[test]
fn only_the_overlay_confirms_a_recording_and_only_its_own_and_once() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.press("one").await;
        f.speak(SECOND);
        let own = json!({ "request": { "intentId": "one", "sessionId": session } });
        for label in ["dashboard", "other"] {
            let refused = confirm_from(&window(&f, label), own.clone()).await;
            assert_eq!(refused.unwrap_err()["code"], "invalid_owner", "{label}");
            f.assert_withheld("one").await;
        }
        for request in [
            json!({ "intentId": "one", "sessionId": "another" }),
            json!({ "intentId": "another", "sessionId": session }),
            json!({ "intentId": "one", "sessionId": "" }),
            json!({ "intentId": "one", "sessionId": format!("{session}\n") }),
            json!({ "intentId": "one" }),
            json!({ "sessionId": session }),
            json!({ "intentId": "one", "sessionId": session, "force": true }),
        ] {
            let sent = json!({ "request": request });
            confirm_from(&f.overlay, sent).await.expect_err("refused");
            f.assert_withheld("one").await;
        }
        confirm_from(&f.overlay, own.clone()).await.unwrap();
        let mut peer = f.connect().await;
        let replayed = confirm_from(&f.overlay, own).await.unwrap_err();
        assert_eq!(replayed["code"], "invalid_reservation");
        assert_eq!(peer.audio(9).await.len(), 9 * CHUNK);
        assert!(!f.provider.has_connection(), "a second socket opened");
        assert_eq!(f.store.calls(), ["construct", "read"]);
    });
}

// Keep: a confirmation that comes too late reaches neither its own recording nor the next one.
#[test]
fn a_confirmation_is_void_once_its_recording_ended() {
    for case in [
        "canceled",
        "repeated",
        "stopped",
        "interrupted",
        "canceled dictation",
        "overlay closed",
        "quit",
    ] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let first = f.press("one").await;
            f.speak(SECOND / 5);
            match case {
                "canceled" => f
                    .capture
                    .cancel(cancel("one", &first, "user_cancelled"))
                    .unwrap(),
                "repeated" => f.retire("one", &first).unwrap(),
                "stopped" => drop(f.stop("one", &first)),
                "interrupted" => f
                    .input
                    .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]),
                "canceled dictation" => f.end(End::User, &first).await,
                "overlay closed" => f.end(End::Overlay, &first).await,
                _ => f.end(End::Quit, &first).await,
            }
            let refused = f.confirm("one", &first).await.unwrap_err();
            assert_eq!(refused["code"], "invalid_reservation", "{case}");
            f.assert_withheld("one").await;
            if case == "quit" {
                return;
            }
            if case == "canceled dictation" {
                f.capture
                    .cancel(cancel("one", &first, "user_cancelled"))
                    .unwrap();
            }
            let second = f.press("two").await;
            f.speak(SECOND);
            f.confirm("one", &first).await.unwrap_err();
            f.confirm("one", &second).await.unwrap_err();
            f.confirm("two", &first).await.unwrap_err();
            f.assert_withheld("two").await;
            f.confirm("two", &second).await.unwrap();
            let mut peer = f.connect().await;
            assert_eq!(peer.audio(9).await.len(), 9 * CHUNK);
            assert!(f.states("one").is_empty(), "{case}");
            assert_eq!(f.states("two"), ["transcribing"], "{case}");
            assert_eq!(f.history(), 0);
        });
    }
}

// Keep: a gesture that is over by its time or whose cancellation failed has decided nothing.
#[test]
fn neither_time_nor_a_failed_cancellation_confirms_a_recording() {
    run(async {
        let f = armed_fixture(Protocol::Json);
        let (session, armed) = press_armed(&f, "one").await;
        f.speak(SECOND);
        f.retire("one", "another").unwrap_err();
        f.assert_withheld("one").await;
        f.app.state::<RepeatPaste>().expire(&armed);
        assert!(!armed.load(Ordering::Acquire));
        tick(Duration::from_secs(5)).await;
        f.assert_withheld("one").await;
        f.retire("one", &session).unwrap();
        f.check_gone().await;
        f.assert_withheld("one").await;
    });
}

// Keep: while macOS asks for the microphone nothing is recorded yet, so nothing can be confirmed,
// and a press that ends during the question records nothing later.
#[test]
fn a_press_that_waits_for_the_permission_cannot_be_confirmed() {
    for canceled in [false, true] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let started = start_undecided_capture(&f.overlay, "one", async |_, capture| {
                tick(Duration::from_secs(5)).await;
                f.confirm("one", "guessed").await.unwrap_err();
                if canceled {
                    let mut cancel = cancel("one", "", "user_cancelled");
                    cancel.session_id = None;
                    capture.cancel(cancel).unwrap();
                }
                Ok(())
            });
            let started = started.await;
            if canceled {
                let code = started.unwrap_err().code;
                assert_eq!(code, CaptureErrorCode::CaptureCancelled);
                f.confirm("one", "guessed").await.unwrap_err();
                f.assert_withheld("one").await;
                return;
            }
            f.speak(SECOND);
            f.assert_withheld("one").await;
            f.confirm("one", &started.unwrap().session_id)
                .await
                .unwrap();
            assert_eq!(f.connect().await.audio(9).await.len(), 9 * CHUNK);
        });
    }
}

// Keep: the cancellation wins over a confirmation that was accepted and has not run yet.
#[test]
fn a_recording_canceled_right_after_its_confirmation_is_not_sent() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.press("one").await;
        f.speak(SECOND);
        super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
        f.retire("one", &session).unwrap();
        f.check_gone().await;
        f.assert_withheld("one").await;
    });
}

// Keep: a start that no gesture can repeat is confirmed the moment its reply arrives. The reply
// must not leave before the recording can be confirmed, or that dictation fails.
#[test]
fn a_recording_can_be_confirmed_before_its_start_reply_leaves_the_capture() {
    for (outcome, accepted) in [("play_returned", false), ("first_callback", true)] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let app = f.app.handle().clone();
            let (answered, go_on) = f.hold_capture(outcome, move |event| {
                let session = event.session_id.as_deref().unwrap();
                super::super::confirm_live(&app, "one", session)
            });
            let replied = Cell::new(false);
            let start = async {
                let session = f.press("one").await;
                replied.set(true);
                session
            };
            let held = async {
                let mut answer = None::<Result<(), CaptureError>>;
                until(|| {
                    answer = answered.try_recv().ok();
                    answer.is_some()
                })
                .await;
                // Enough turns for a reply that has already left to arrive.
                for _ in 0..100 {
                    next(Duration::ZERO).await;
                }
                let too_early = replied.get();
                drop(go_on);
                (answer.unwrap(), too_early)
            };
            let (session, (answer, too_early)) = join(start, held).await;
            assert!(!too_early, "the start reply left during {outcome}");
            let refused = answer.err().map(|error| error.code);
            let expected = (!accepted).then_some(CaptureErrorCode::InvalidReservation);
            assert_eq!(refused, expected, "{outcome}");
            f.speak(SECOND);
            if !accepted {
                f.assert_withheld("one").await;
            }
            // The one that was refused is not kept, and the one that was accepted is used up.
            let confirmed = f.confirm("one", &session).await;
            assert_eq!(confirmed.is_ok(), !accepted, "{outcome}");
            assert_eq!(f.connect().await.audio(9).await.len(), 9 * CHUNK);
        });
    }
}

// Keep: a cancellation counts from the moment it is asked for. The capture may be busy and tell
// the recording only later.
#[test]
fn a_confirmed_recording_is_not_sent_while_its_cancellation_waits_for_the_capture() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.press("one").await;
        f.speak(SECOND);
        let (busy, go_on) = f.hold_capture("stream_error", |_| ());
        f.input.report([cpal::ErrorKind::Xrun]);
        until(|| busy.try_recv().is_ok()).await;
        super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
        f.capture
            .cancel(cancel("one", &session, "user_cancelled"))
            .unwrap();
        tick(Duration::from_secs(1)).await;
        f.assert_withheld("one").await;
        drop(go_on);
        f.check_gone().await;
        f.assert_withheld("one").await;
    });
}

/// Ends a recording that nobody confirms, by its queue or by its stop.
pub(super) async fn end_unconfirmed(f: &Fixture, overflows: bool) -> SttJobError {
    let session = f.press("one").await;
    f.speak(SECOND);
    if overflows {
        f.speak(12 * SECOND);
        while f.capture.snapshot().unwrap().phase != CapturePhase::Idle {
            next(Duration::from_millis(50)).await;
        }
    }
    let stopped = tokio::time::Instant::now();
    let meta = f.capture.stop(StopCapture {
        owner: owner("overlay"),
        intent_id: "one".into(),
        session_id: session,
    });
    let meta = meta.unwrap();
    let release = f.release(&TranscribeArtifactRequest {
        artifact_id: meta.artifact_id,
        intent_id: meta.intent_id,
        session_id: meta.session_id,
    });
    if !overflows {
        tick(LIVE_DRAIN_TIMEOUT).await;
    }
    let error = release.await.unwrap().unwrap_err();
    assert!(stopped.elapsed() <= LIVE_DRAIN_TIMEOUT);
    assert!(!error.retryable && error.recovery.is_none() && error.fallback.is_none());
    f.assert_withheld("one").await;
    f.check_gone().await;
    error
}

// Keep: a decision that never comes costs no more than the queue and the drain, and it ends in an
// error, not in a dictation.
#[test]
fn a_recording_that_nobody_confirms_fails_in_bounded_time_and_memory() {
    for (overflows, code) in [
        (true, SttJobErrorCode::ProviderFailed),
        (false, SttJobErrorCode::ProviderTimeout),
    ] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            assert_eq!(end_unconfirmed(&f, overflows).await.code, code);
        });
    }
}

// Keep: the renderer waits for no gesture unless native asks for it, so a recorded dictation must
// not carry the field.
#[test]
fn only_a_live_recording_asks_for_a_confirmation() {
    for live in [true, false] {
        run(async {
            let f = Fixture::with(Protocol::Json, live, |_| {});
            let started = start_undecided_capture(&f.overlay, "one", async |_, _| Ok(())).await;
            let started = started.unwrap();
            let reply = serde_json::to_value(&started).unwrap();
            let expected = live.then_some(&Value::Bool(true));
            assert_eq!(reply.get("liveConfirmationRequired"), expected);
            let confirmed = f.confirm("one", &started.session_id).await;
            assert_eq!(confirmed.is_ok(), live);
        });
    }
}

/// Lets `app` use the model of `hosted`. The app keeps its own settings, so they name the item the
/// fixture uses.
fn correct_with(app: &impl tauri::Manager<tauri::test::MockRuntime>, hosted: &HostedFixture) {
    let storage = app.state::<EchoStorage>();
    let groq = ProviderId::GroqWhisperTurbo.as_str();
    storage.set_provider_key_saved(groq, true).unwrap();
    let revision = storage.read_settings().unwrap().revision;
    let slot = crate::providers::keys::GroqSlot::Speech;
    storage.select_groq(revision, slot, None).unwrap();
    assert!(app.manage(hosted.polish.clone()));
}

/// The user turns on GPT-OSS 20B in the dashboard, for drafts as well if `is_live`.
async fn use_hosted(hosted: &HostedFixture, is_live: bool) {
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    let root = tempfile::tempdir().unwrap();
    let storage = crate::storage::test_support::initialized(&root.path().join("db"));
    let credentials = CredentialService::new(hosted.store.clone());
    credentials.polish.bind(&hosted.polish);
    let gate = Arc::default();
    let row = fixture_saved(&credentials, &storage, &gate, KeyAddress::GroqSpeech);
    hosted.store.reset_calls();
    let app = tauri::test::mock_builder()
        .manage(storage)
        .manage(credentials)
        .manage(hosted.polish.clone())
        .invoke_handler(tauri::generate_handler![
            crate::commands::polish::use_hosted_polish
        ])
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    let dashboard = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default());
    let dashboard = dashboard.build().unwrap();
    let status = json!(hosted.polish.request(Action::Read, "").unwrap());
    let mut intent = json!({
        "modelId": "gpt", "provider": "groq", "generation": status["generation"],
        "credentialGeneration": row, "consent": true,
    });
    if is_live {
        intent["timing"] = "live".into();
        intent["draftConsent"] = true.into();
    }
    let used = call(&dashboard, "use_hosted_polish", intent).await.unwrap();
    assert_eq!(used["hosted"]["active"], true);
    // The reader keeps what it needs of the key. The rest of that app may go.
    assert!(hosted.store.read_accounts().is_empty());
}

/// Each draft of an app as it is handed over: the recording it belongs to, and its correction.
pub(super) type Drafts = mpsc::UnboundedReceiver<(String, Option<String>)>;

/// Lets recordings of `app` in pieces be corrected by `hosted` while the user speaks, and notes what
/// they hand over.
pub(super) fn take_drafts(
    app: &impl tauri::Manager<tauri::test::MockRuntime>,
    hosted: &HostedFixture,
) -> Drafts {
    correct_with(app, hosted);
    let (taken, drafts) = mpsc::unbounded_channel();
    let asked = Mutex::new(std::collections::HashSet::new());
    assert!(
        app.manage(super::super::DraftConsumer(Box::new(move |intent| {
            assert!(
                asked.lock().unwrap().insert(intent.to_owned()),
                "asked twice"
            );
            let (taken, intent) = (taken.clone(), intent.to_owned());
            AcceptDraft::Observer(Arc::new(move |_, edit| {
                let edit = edit.map(|edit| edit.text().to_owned());
                let _ = taken.send((intent.clone(), edit));
            }))
        })))
    );
    drafts
}

const HEARD: &str = "la muestra de hoy va a quedar lista antes de las ocho";
/// The same with the Replacement of the fixture.
const TEXT: &str = "la sustituto de hoy va a quedar lista antes de las ocho";

/// What a window hears of the jobs and of the words of a recording.
fn hears(window: &Window, name: &str) -> Arc<Mutex<Vec<Value>>> {
    let heard = Arc::<Mutex<Vec<_>>>::default();
    let log = heard.clone();
    window.listen(name, move |event| {
        let event = serde_json::from_str(event.payload()).unwrap();
        log.lock().unwrap().push(event);
    });
    heard
}

/// The slow companies that the overlay hears of.
pub(super) struct Slow(Arc<Mutex<Vec<Value>>>);

impl Slow {
    pub fn of(overlay: &Window) -> Self {
        Self(hears(overlay, "echo-hosted-wait"))
    }

    /// Requires that it was told `expected` by now, in this order and for `request` alone. It hears
    /// that from another thread, while the clock stands still.
    pub async fn check(&self, (id, session): (&str, &str), expected: &[Value], case: &str) {
        let names = |at: usize, expected: &Value| {
            let mut told = json!({ "intentId": id, "sessionId": session, "revision": at + 1 });
            let fields = told.as_object_mut().unwrap();
            fields.extend(expected.as_object().unwrap().clone());
            told
        };
        settle().await;
        until(|| self.0.lock().unwrap().len() >= expected.len()).await;
        let mut told = self.0.lock().unwrap().clone();
        for told in &mut told {
            let sequence = told.as_object_mut().unwrap().remove("jobSequence");
            assert!(sequence.is_some_and(|it| it.is_u64()), "{case}");
        }
        let expected: Vec<_> = (0..).zip(expected).map(|(at, it)| names(at, it)).collect();
        assert_eq!(told, expected, "{case}");
    }
}

/// The overlay may show the text of `result` before its delivery, while this `activation` lasts.
fn check_shown(result: &TranscribeArtifactResult, activation: Option<u64>) {
    let shown = json!(result).get("hostedFinal").cloned();
    let expected = activation.map(|activation| json!({ "activation": activation, "tailStart": 0 }));
    assert_eq!(shown, expected);
}

/// The overlay was told of all the speech at `ordinal`, and of its edit if there is an `activation`.
fn check_told(told: &Value, ordinal: u32, revision: u64, activation: Option<u64>, names: &Value) {
    let (text, changed) = match activation {
        Some(_) => (format!("Entonces {TEXT}"), json!([{"start": 0, "end": 8}])),
        None => (TEXT.to_owned(), json!([{"start": 3, "end": 12}])),
    };
    let mut draft = json!({ "revision": revision });
    if let Some(activation) = activation {
        draft["activation"] = activation.into();
    }
    let mut expected = names.clone();
    expected["ordinal"] = ordinal.into();
    expected["text"] = text.into();
    expected["changedWords"] = changed;
    expected["draft"] = draft;
    let mut told = told.clone();
    // Where the Replacements were made is for the speech alone. Other tests check it.
    let corrections = told.as_object_mut().unwrap().remove("corrections");
    assert!(activation.is_none() || corrections.is_none());
    assert_eq!(told, expected);
}

/// How a live recording ends after the answer to its draft.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    Same,
    /// The model gave the draft back as it was.
    Unchanged,
    OtherWords,
    /// The next recording starts while the paste waits.
    Superseded,
}

/// A live recording that is released after the answer to its draft, from its key press to its paste.
/// The overlay alone hears the speech, its edit and then the speech again. The final text is made of
/// the speech, and only other words are sent once more.
pub(super) fn check_live_drafts<F: std::ops::Deref<Target = Fixture>>(start: impl Fn() -> F) {
    for ends in [
        Ends::Same,
        Ends::Unchanged,
        Ends::OtherWords,
        Ends::Superseded,
    ] {
        let mut left = None;
        run(async {
            let f = start();
            let logs = release_drafted(&f, ends).await;
            left = Some((f, logs));
        });
        // The runtime of the recording has ended, and that waits until nobody tells the overlay any
        // more.
        let (f, (told, elsewhere)) = left.unwrap();
        assert_eq!(*f.told.borrow(), told, "{ends:?}");
        assert!(
            elsewhere.lock().unwrap().is_empty(),
            "another window heard it"
        );
    }
}

/// Answers what the overlay heard before the stop, and the log of the dashboard.
async fn release_drafted(f: &Fixture, ends: Ends) -> (Vec<Value>, Arc<Mutex<Vec<Value>>>) {
    let is_changed = ends != Ends::Unchanged;
    let answer = move |text: &str| {
        if is_changed {
            format!("Entonces {text}")
        } else {
            text.to_owned()
        }
    };
    let hosted = HostedFixture::live(HostedModel::Gpt);
    let mut drafts = take_drafts(&f.app, &hosted);
    let sent = Arc::<Mutex<Vec<String>>>::default();
    let log = sent.clone();
    hosted.answer_with(move |text| {
        let edit = answer(&text);
        log.lock().unwrap().push(text);
        async move { HostedReply::Edit(edit) }
    });
    let dashboard = window(f, "dashboard");
    let elsewhere = hears(&dashboard, "echo-partial-transcript");
    let jobs = hears(&f.overlay, "echo-stt-job");
    let session = f.press("one").await;
    let own = json!({ "request": { "intentId": "one", "sessionId": session } });
    let refused = confirm_from(&dashboard, own).await;
    assert_eq!(refused.unwrap_err()["code"], "invalid_owner");
    f.confirm("one", "another").await.unwrap_err();
    // On this thread, whose clock stands still.
    super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
    let mut peer = f.connect().await;
    f.speak(SECOND);
    f.capture.advance_time(Duration::from_secs(1));
    for _ in 0..9 {
        // Nova-3 hears what was recorded already at no more than this pace.
        tick(Duration::from_millis(80)).await;
        peer.audio(1).await;
    }
    peer.interim(0, HEARD).await;
    f.shows(TEXT).await;
    assert!(sent.lock().unwrap().is_empty());
    tick(Duration::from_secs(5)).await;
    let draft = drafts.recv().await.unwrap();
    let edit = is_changed.then(|| answer(TEXT));
    assert_eq!(draft, ("one".into(), edit));
    let shown = 1 + usize::from(is_changed);
    f.hears(shown).await;
    peer.committed(0, HEARD).await;
    let told = f.hears(shown + 1).await;

    let job = &jobs.lock().unwrap()[0]["jobSequence"].clone();
    let names = json!({
        "live": true, "sessionId": session, "jobSequence": job, "dictationId": "one",
    });
    let revision = |at: usize| told[at]["draft"]["revision"].as_u64().unwrap();
    let activation = hosted.polish.ready().unwrap().activation();
    assert!(activation.is_some());
    check_told(&told[0], 1, revision(0), None, &names);
    if is_changed {
        check_told(&told[1], 2, revision(0), activation, &names);
    }
    let last = &told[shown];
    assert!(revision(shown) > revision(0));
    assert_eq!((&last["ordinal"], &last["text"]), (&json!(4), &json!(TEXT)));

    // What the provider was asked meanwhile, up to here.
    peer.send(Message::Ping("read".into())).await;
    while peer.socket.next().await.unwrap().unwrap() != Message::Pong("read".into()) {}
    let request = f.stop("one", &session);
    let release = f.release(&request);
    peer.audio(1).await;
    let (last, whole, purposes) = match ends {
        Ends::OtherWords => (
            "y media",
            format!("{TEXT} y media"),
            &["preview", "final"][..],
        ),
        _ => ("", TEXT.to_owned(), &["preview"][..]),
    };
    finish(&mut peer, 1, last).await;
    let result = release.await.unwrap().unwrap();
    assert_eq!(result.transcript.text, answer(&whole), "{ends:?}");
    assert_eq!(sent.lock().unwrap()[..], [TEXT, &whole][..purposes.len()]);
    assert!(drafts.try_recv().is_err(), "a late draft");
    // An added word has no place in the speech, so no change of that edit has a mark.
    let marks = json!({ "tailStart": 0, "edits": [{ "start": 3, "end": 12 }] });
    let marks = if is_changed { Value::Null } else { marks };
    assert_eq!(json!(result.corrections), marks, "{ends:?}");
    check_shown(&result, activation);
    let original = Some(&*whole).filter(|_| is_changed);
    f.check_drafted(&result.transcript.id, purposes, original);
    let other = if is_changed { &whole } else { "Entonces" };
    let is_superseded = ends == Ends::Superseded;
    let is_pasted = f.check_pasted(&request, &result, other, is_superseded);
    assert_eq!(is_pasted.await, !is_superseded, "{ends:?}");
    if !is_superseded {
        f.check_ended();
    }
    (told, elsewhere)
}

// Keep: what the user allows in the dashboard is all that a recording needs. With drafts allowed the
// overlay is told the edit before the stop and the release uses it again, whether the speech is live or
// comes in pieces. With the final text alone nothing is sent before the stop. No text goes out twice,
// not when the model had nothing to change and not when the user turned it off before the stop.
#[test]
fn a_use_in_the_dashboard_decides_what_both_kinds_of_recording_send() {
    let cases = ["final only", "edited", "unchanged", "turned off"];
    for (is_live, how) in [true, false]
        .into_iter()
        .flat_map(|is_live| cases.map(|how| (is_live, how)))
    {
        run(async {
            let has_drafts = how != "final only";
            let is_changed = how != "unchanged";
            let case = format!("live speech: {is_live}, {how}");
            let f = Fixture::with(Protocol::Json, is_live, |app| {
                if !is_live {
                    let speech = Hears(HEARD, Arc::default());
                    app.manage(Arc::new(speech) as Arc<dyn SegmentProvider>);
                }
            });
            let hosted = HostedFixture::off_for(HostedModel::Gpt);
            correct_with(&f.app, &hosted);
            let sent = Arc::<Mutex<Vec<String>>>::default();
            let is_sent = Arc::<tokio::sync::Notify>::default();
            let (log, told) = (sent.clone(), is_sent.clone());
            hosted.answer_with(move |text| {
                log.lock().unwrap().push(text.clone());
                told.notify_one();
                let answer = if is_changed {
                    format!("Entonces {text}")
                } else {
                    text
                };
                async move { HostedReply::Edit(answer) }
            });
            use_hosted(&hosted, has_drafts).await;

            let started = start_undecided_capture(&f.overlay, "one", async |_, _| Ok(())).await;
            let started = started.unwrap();
            let session = started.session_id;
            let is_asked = is_live || has_drafts;
            assert_eq!(started.live_confirmation_required, is_asked, "{case}");
            if is_asked {
                super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
            }
            let mut peer = None;
            if is_live {
                let mut live = f.connect().await;
                f.speak(SECOND);
                live.audio(9).await;
                live.interim(0, HEARD).await;
                f.shows(TEXT).await;
                peer = Some(live);
            } else {
                f.speak(2 * SECOND);
                f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
                f.hears(1).await;
            }
            settle().await;
            assert!(sent.lock().unwrap().is_empty(), "{case}");
            tick(Duration::from_secs(5)).await;
            if has_drafts {
                // The key is read on a thread that the paused clock does not drive.
                is_sent.notified().await;
            }
            settle().await;
            let before = Vec::from_iter(has_drafts.then_some(TEXT));
            assert_eq!(*sent.lock().unwrap(), before, "{case}");
            let edit = format!("Entonces {TEXT}");
            if has_drafts && is_changed {
                let told = f.hears(2).await;
                assert_eq!(told[1]["text"], edit, "{case}");
                let activation = hosted.polish.ready().unwrap().activation();
                assert_eq!(told[1]["draft"]["activation"], json!(activation), "{case}");
            }

            if how == "turned off" {
                hosted.off();
            }
            let request = f.stop("one", &session);
            let release = f.release(&request);
            if let Some(live) = &mut peer {
                live.audio(1).await;
                finish(live, 0, HEARD).await;
            }
            let result = release.await.unwrap().unwrap();
            let is_used = matches!(how, "final only" | "edited");
            let (text, other) = if is_used {
                (&*edit, TEXT)
            } else {
                (TEXT, &*edit)
            };
            assert_eq!(result.transcript.text, text, "{case}");
            assert_eq!(*sent.lock().unwrap(), [TEXT], "{case}");
            let id = &result.transcript.id;
            if has_drafts {
                f.check_drafted(id, &["preview"], is_used.then_some(TEXT));
            } else {
                let noted = &saved_corrections(&f.history_file(), id)[..2];
                let only = "groq openai/gpt-oss-20b final final succeeded possible";
                assert_eq!(noted, ["attempted complete", only], "{case}");
            }
            assert!(f.check_pasted(&request, &result, other, false).await);
        });
    }
}

/// Lets the clock reach this many milliseconds after `sent`, while a live provider answers its pings.
async fn at(peer: &mut Option<Peer>, sent: Instant, ms: u64) {
    settle().await;
    let rest = sent + Duration::from_millis(ms) - Instant::now();
    match peer {
        Some(live) => drop(live.attend(rest).await),
        None => tick(rest).await,
    }
}

// Keep: the user learns which company is slow from the tenth second of its request until the answer,
// and that answer still counts in the thirtieth. The stop drops a draft without an answer together
// with its warning, and the final text has a request and a warning of its own.
#[test]
fn a_slow_correction_is_named_and_its_late_answer_is_pasted_once() {
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    use HostedModel::{Gpt, Haiku, Luna};
    const ANSWER: Duration = Duration::from_millis(29_999);
    let cases = ["final only", "draft", "stop"].map(|how| [(true, how), (false, how)]);
    for ((is_live, how), (model, company)) in cases.into_iter().flatten().flat_map(|case| {
        [(Gpt, "groq"), (Haiku, "anthropic"), (Luna, "openai")].map(|model| (case, model))
    }) {
        run(async {
            let has_drafts = how != "final only";
            let case = format!("{company}, live speech: {is_live}, {how}");
            let f = Fixture::with(Protocol::Json, is_live, |app| {
                if !is_live {
                    let speech = Hears(HEARD, Arc::default());
                    app.manage(Arc::new(speech) as Arc<dyn SegmentProvider>);
                }
            });
            let slow = Slow::of(&f.overlay);
            let elsewhere = hears(&window(&f, "dashboard"), "echo-hosted-wait");
            let hosted = if has_drafts {
                HostedFixture::live(model)
            } else {
                let hosted = HostedFixture::off_for(model);
                hosted.activate(model);
                hosted
            };
            // The settings of the app name the key that the fixture uses.
            let address = match model {
                Gpt => KeyAddress::GroqSpeech,
                Haiku => KeyAddress::Anthropic,
                Luna => KeyAddress::OpenAi,
            };
            let (credentials, storage) = (
                f.app.state::<CredentialService>(),
                f.app.state::<EchoStorage>(),
            );
            fixture_saved(&credentials, &storage, &Arc::default(), address);
            assert!(f.app.manage(hosted.polish.clone()));
            let (asked, mut requests) = mpsc::unbounded_channel();
            hosted.answer_with(move |text| {
                asked.send((text.clone(), Instant::now())).unwrap();
                async move {
                    tokio::time::sleep(ANSWER).await;
                    HostedReply::Edit(format!("Entonces {text}"))
                }
            });
            let session = f.press("one").await;
            let own = ("one", &*session);
            let confirmed = Instant::now();
            if is_live || has_drafts {
                super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
            }
            let mut peer = None;
            if is_live {
                let mut live = f.connect().await;
                f.speak(SECOND);
                live.audio(9).await;
                live.interim(0, HEARD).await;
                f.shows(TEXT).await;
                peer = Some(live);
            } else {
                f.speak(2 * SECOND);
                f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
                f.hears(1).await;
            }
            let activation = hosted.polish.ready().unwrap().activation().unwrap();
            let named = json!({ "company": company, "activation": activation });
            let mut told = Vec::new();
            if has_drafts {
                // The clock stands still while another thread reads the key.
                at(&mut peer, confirmed, 5_000).await;
                let (text, sent) = requests.recv().await.unwrap();
                assert_eq!(text, TEXT, "{case}");
                at(&mut peer, sent, 9_999).await;
                slow.check(own, &told, &case).await;
                at(&mut peer, sent, 10_000).await;
                told.push(json!({ "draft": named }));
                slow.check(own, &told, &case).await;
                if how == "draft" {
                    at(&mut peer, sent, 29_998).await;
                    slow.check(own, &told, &case).await;
                    at(&mut peer, sent, 29_999).await;
                    told.push(json!({}));
                    slow.check(own, &told, &case).await;
                    assert_eq!(f.hears(2).await[1]["text"], format!("Entonces {TEXT}"));
                }
            }
            let request = f.stop("one", &session);
            let release = f.release(&request);
            if how == "stop" {
                told.push(json!({}));
                slow.check(own, &told, &case).await;
            }
            if let Some(live) = &mut peer {
                live.audio(1).await;
                finish(live, 0, HEARD).await;
            }
            if how != "draft" {
                let (text, sent) = requests.recv().await.unwrap();
                assert_eq!(text, TEXT, "{case}");
                at(&mut None, sent, 9_999).await;
                slow.check(own, &told, &case).await;
                at(&mut None, sent, 10_000).await;
                told.push(json!({ "final": named }));
                slow.check(own, &told, &case).await;
                at(&mut None, sent, 29_999).await;
                told.push(json!({}));
            }
            let result = release.await.unwrap().unwrap();
            slow.check(own, &told, &case).await;
            assert_eq!(result.transcript.text, format!("Entonces {TEXT}"), "{case}");
            assert!(json!(result).get("correctionNotice").is_none(), "{case}");
            assert!(requests.try_recv().is_err(), "{case}: another request");
            assert!(f.check_pasted(&request, &result, TEXT, false).await);
            tick(Duration::from_secs(60)).await;
            slow.check(own, &told, &case).await;
            assert!(elsewhere.lock().unwrap().is_empty(), "{case}");
        });
    }
}

// Keep: once the local model has replaced the provider, no answer to what the provider heard is used,
// not even when the local text is the same. That text gets one request of its own. Only the fake local
// engine can finish such a recording.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn the_local_text_after_a_failed_provider_gets_a_correction_of_its_own() {
    use super::fallback::{chosen, Helper};
    use crate::services::dictation::fallback::Open;
    for protocol in PROTOCOLS {
        run(async {
            let helper = Arc::new(Helper::default());
            *helper.words.lock().unwrap() = Some(HEARD);
            let open = helper.open() as Open;
            let f = Fixture::with(protocol, true, |app| {
                app.manage(open);
            });
            f.patch(json!({"hostedFallback": chosen(), "deepgramMode": "live"}));
            let hosted = HostedFixture::live(HostedModel::Gpt);
            let mut drafts = take_drafts(&f.app, &hosted);
            let sent = Arc::<Mutex<Vec<String>>>::default();
            let log = sent.clone();
            hosted.answer_with(move |text| {
                log.lock().unwrap().push(text.clone());
                async move { HostedReply::Edit(format!("Entonces {text}")) }
            });
            let session = f.press("one").await;
            super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
            let mut peer = f.connect().await;
            f.speak(SECOND);
            peer.audio(9).await;
            peer.interim(0, HEARD).await;
            f.shows(TEXT).await;
            tick(Duration::from_secs(5)).await;
            let edit = format!("Entonces {TEXT}");
            let draft = drafts.recv().await.unwrap();
            assert_eq!(draft, ("one".into(), Some(edit.clone())));
            peer.failure("fixture_failed").await;
            while f.states("one") != ["transcribing", "fallback_pending"] {
                next(Duration::from_millis(50)).await;
            }
            let request = f.stop("one", &session);
            let result = f.release(&request).await.unwrap().unwrap();
            assert_eq!(result.transcript.provider_id, "local");
            assert_eq!(result.transcript.text, edit);
            assert_eq!(*sent.lock().unwrap(), [TEXT; 2]);
            f.check_drafted(&result.transcript.id, &["preview", "final"], Some(TEXT));
            assert!(f.check_pasted(&request, &result, TEXT, false).await);
        });
    }
}

/// Speech recognition that hears the same words in every piece, and tells when it is asked.
pub(super) struct Hears(pub(super) &'static str, pub(super) Arc<Notify>);

impl SegmentProvider for Hears {
    fn transcribe(&self, settings: FrozenJobSettings, _: Arc<[u8]>, _: DispatchGate) -> Heard<'_> {
        self.1.notify_one();
        Box::pin(async move {
            Ok(TranscriptionResult {
                transcript: self.0.into(),
                edges: None,
                provider_id: settings.provider_id,
                provider_model: hosted(&settings).model(),
                provider_ms: 1,
            })
        })
    }

    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        gate: DispatchGate,
    ) -> Heard<'_> {
        self.transcribe(settings, audio, gate)
    }

    fn transcribe_whole(
        &self,
        _: FrozenJobSettings,
        _: NativeAudioArtifact,
        _: DispatchGate,
    ) -> Heard<'_> {
        unreachable!()
    }
}

// Keep: with somebody who takes the drafts, a recording in pieces asks for the same confirmation as
// a live one and accepts it under the same rules. The five seconds run from it, a newer recording
// changes nothing for the older one, which is pasted with the answer to its draft and sends nothing
// more. History has one row for each request.
#[test]
fn a_recording_in_pieces_has_drafts_once_the_overlay_confirms_it() {
    let mut left = None;
    run(async {
        let asked = Arc::<Notify>::default();
        let f = Fixture::with(Protocol::Json, false, |app| {
            app.manage(RepeatPaste::default());
            app.manage(Arc::new(Hears(HEARD, asked.clone())) as Arc<dyn SegmentProvider>);
        });
        let hosted = HostedFixture::live(HostedModel::Gpt);
        let mut drafts = take_drafts(&f.app, &hosted);
        let sent = Arc::<Mutex<Vec<String>>>::default();
        let log = sent.clone();
        hosted.answer_with(move |text| {
            log.lock().unwrap().push(text.clone());
            async move { HostedReply::Edit(format!("Entonces {text}")) }
        });

        let (session, armed) = press_armed(&f, "one").await;
        f.speak(2 * SECOND);
        f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
        // Speech recognition does not wait for the gesture.
        asked.notified().await;
        assert_eq!(f.states("one"), ["transcribing"]);
        tick(Duration::from_secs(20)).await;
        let own = json!({ "request": { "intentId": "one", "sessionId": session } });
        let dashboard = window(&f, "dashboard");
        let elsewhere = hears(&dashboard, "echo-partial-transcript");
        let refused = confirm_from(&dashboard, own).await;
        assert_eq!(refused.unwrap_err()["code"], "invalid_owner");
        f.confirm("one", "another").await.unwrap_err();
        f.confirm("another", &session).await.unwrap_err();
        assert!(armed.load(Ordering::Acquire));
        assert!(sent.lock().unwrap().is_empty());

        // On this thread, whose clock stands still.
        super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
        assert!(!armed.load(Ordering::Acquire), "it can still repeat");
        let replayed = f.confirm("one", &session).await.unwrap_err();
        assert_eq!(replayed["code"], "invalid_reservation");
        settle().await;
        tick(Duration::from_millis(4_999)).await;
        assert!(hosted.store.read_accounts().is_empty());
        tick(Duration::from_millis(1)).await;
        let edit = format!("Entonces {TEXT}");
        let draft = drafts.recv().await.unwrap();
        assert_eq!(draft, ("one".into(), Some(edit.clone())));
        assert_eq!(*sent.lock().unwrap(), [TEXT]);
        // The speech showed before the gesture was known. Its edit shows before the user stops.
        let told = f.hears(2).await;
        let names = json!({
            "sessionId": session, "jobSequence": told[0]["jobSequence"], "dictationId": "one",
            "canCorrect": true,
        });
        let revision = told[0]["draft"]["revision"].as_u64().unwrap();
        let activation = hosted.polish.ready().unwrap().activation();
        assert!(activation.is_some());
        check_told(&told[0], 1, revision, None, &names);
        check_told(&told[1], 2, revision, activation, &names);

        let request = f.stop("one", &session);
        f.confirm("one", &session).await.unwrap_err();
        let newer = f.press("two").await;
        let result = f.release(&request).await.unwrap().unwrap();
        assert_eq!(result.transcript.text, edit);
        assert_eq!(*sent.lock().unwrap(), [TEXT]);
        assert!(drafts.try_recv().is_err(), "a late draft");
        check_shown(&result, activation);
        f.check_drafted(&result.transcript.id, &["preview"], Some(TEXT));
        assert!(f.check_pasted(&request, &result, TEXT, false).await);
        // A stale call of the first recording does nothing for the second.
        f.confirm("two", &session).await.unwrap_err();
        f.confirm("two", &newer).await.unwrap();
        f.capture
            .cancel(cancel("two", &newer, "user_cancelled"))
            .unwrap();
        f.confirm("two", &newer).await.unwrap_err();
        tick(Duration::from_secs(20)).await;
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(drafts.try_recv().is_err());
        left = Some((f, told, elsewhere));
    });
    // Nobody tells the overlay any more, because the runtime has ended.
    let (f, told, elsewhere) = left.unwrap();
    assert_eq!(*f.told.borrow(), told);
    assert!(elsewhere.lock().unwrap().is_empty());
}

// Keep: the answer to a draft is saved with the marks of its own changes, counted in UTF-16 like the
// overlay does. Once its permission ends between the release and the commit, the speech is saved with
// the marks of its own Replacements. If it ends after the commit, the saved answer stays without its
// marks. Nothing is sent again, and only the saved text can be pasted.
#[test]
fn a_reused_answer_is_saved_with_its_marks_or_leaves_those_of_the_speech() {
    const SAID: &str = "🎧 mañana la muestra, de hoy va a quedar lista antes de las ocho";
    const SPEECH: &str = "🎧 mañana la sustituto, de hoy va a quedar lista antes de las ocho";
    const EDIT: &str = "🎧 Mañana la sustituto, de hoy va a quedar lista antes de las ocho.";
    let ends = [None, Some("before the commit"), Some("after the commit")];
    for (is_changed, revoked) in [true, false]
        .into_iter()
        .flat_map(|c| ends.map(|end| (c, end)))
    {
        let is_revoked = revoked == Some("before the commit");
        let case = format!("changed: {is_changed}, revoked: {revoked:?}");
        run(async {
            let f = Fixture::with(Protocol::Json, false, |app| {
                let speech = Hears(SAID, Arc::default());
                app.manage(Arc::new(speech) as Arc<dyn SegmentProvider>);
            });
            let hosted = HostedFixture::live(HostedModel::Gpt);
            let mut drafts = take_drafts(&f.app, &hosted);
            let sent = Arc::<Mutex<Vec<String>>>::default();
            let log = sent.clone();
            hosted.answer_with(move |text| {
                log.lock().unwrap().push(text);
                let answer = if is_changed { EDIT } else { SPEECH };
                async move { HostedReply::Edit(answer.into()) }
            });
            let session = f.press("one").await;
            f.speak(2 * SECOND);
            f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
            f.hears(1).await;
            super::super::confirm_live(f.app.handle(), "one", &session).unwrap();
            settle().await;
            tick(Duration::from_secs(5)).await;
            let draft = drafts.recv().await.unwrap();
            assert_eq!(draft, ("one".into(), is_changed.then(|| EDIT.into())));
            let activation = hosted.polish.ready().unwrap().activation().unwrap();

            // The command does the same. Here the permission can end between its two steps.
            let request = f.stop("one", &session);
            let entry = f.dictations().entries.lock().unwrap()["one"].clone();
            let (overlay, jobs) = (owner("overlay"), f.jobs());
            let bundle = pipeline::read_bundle(&f.capture, &overlay, &entry.request, true).await;
            let bundle = bundle.unwrap();
            entry.bind(&bundle);
            let audio = bundle.audio.clone();
            let (job, done) = entry.run.release(&audio).await.unwrap();
            let answer = HostedAnswer {
                activation,
                is_changed,
            };
            assert_eq!(done.corrections.hosted, Some(answer), "{case}");
            if is_revoked {
                hosted.off();
            } else if revoked.is_some() {
                // The commit is over when the job is told to be.
                let polish = hosted.polish.clone();
                f.overlay.listen("echo-stt-job", move |_| {
                    let status = json!(polish.request(Action::Read, "").unwrap());
                    let generation = status["generation"].as_str().unwrap();
                    polish.request(Action::Off, generation).unwrap();
                });
            }
            let context = pipeline::TranscriptionContext {
                app: f.app.handle(),
                jobs: &jobs,
                capture: &f.capture,
                owner: &overlay,
            };
            let result = pipeline::finish_transcription(&context, job, bundle, Ok(done)).await;
            let result = result.unwrap();

            let replaced = json!({ "start": 13, "end": 22 });
            let (text, other, original, edits) = if is_changed && !is_revoked {
                let edits = json!([
                    { "start": 3, "end": 9, "fromStart": 3, "fromEnd": 9 },
                    // With the comma, which is part of the same word.
                    { "start": 13, "end": 23 },
                    { "start": 62, "end": 67, "fromStart": 62, "fromEnd": 66 },
                ]);
                (EDIT, SPEECH, Some(SPEECH), edits)
            } else {
                (SPEECH, EDIT, None, json!([replaced]))
            };
            assert_eq!(result.transcript.text, text, "{case}");
            let marks = json!({ "baseOrdinal": 1, "tailStart": 0, "edits": edits });
            let is_withdrawn = is_changed && revoked == Some("after the commit");
            let marks = if is_withdrawn { Value::Null } else { marks };
            assert_eq!(json!(result.corrections), marks, "{case}");
            check_shown(&result, revoked.is_none().then_some(activation));
            assert_eq!(*sent.lock().unwrap(), [SPEECH], "{case}");
            f.check_drafted(&result.transcript.id, &["preview"], original);
            assert!(f.check_pasted(&request, &result, other, false).await);
        });
    }
}

// Keep: a repeat gesture ends the drafts of what its first press recorded, although its speech was
// heard already.
#[test]
fn a_repeat_gesture_makes_no_drafts_of_its_first_press() {
    run(async {
        let asked = Arc::<Notify>::default();
        let f = Fixture::with(Protocol::Json, false, |app| {
            app.manage(RepeatPaste::default());
            let speech = Hears("uno dos tres", asked.clone());
            app.manage(Arc::new(speech) as Arc<dyn SegmentProvider>);
        });
        let hosted = HostedFixture::live(HostedModel::Gpt);
        hosted.answer_with(|_| async { panic!("a request was sent") });
        let mut drafts = take_drafts(&f.app, &hosted);
        let (session, _) = press_armed(&f, "one").await;
        for _ in 0..4 {
            f.speak(2 * SECOND);
            f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
        }
        asked.notified().await;
        assert_eq!(f.states("one"), ["transcribing"]);
        assert!(f.claims_repeat("one", &session));
        f.retire("one", &session).unwrap();
        f.confirm("one", &session).await.unwrap_err();
        tick(Duration::from_secs(20)).await;
        assert!(hosted.store.read_accounts().is_empty());
        assert!(drafts.try_recv().is_err());
        f.check_gone().await;
    });
}
