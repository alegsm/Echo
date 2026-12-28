//! Which key presses let a live recording leave this device. The overlay decides, and until it
//! has confirmed the recording over its own command nothing of it is sent.
use super::live::{finish, next, until, End, Fixture, KEY, SECOND};
use super::*;
use crate::audio::{
    tests::fixtures::owner, CancelCapture, CaptureError, CaptureErrorCode, CapturePhase,
    StopCapture,
};
use crate::commands::audio_capture::{cancel_marking_recopy, start_undecided_capture};
use crate::commands::stt::TranscribeArtifactRequest;
use crate::platform::RepeatFocus;
use crate::services::dictation::live::tests::harness::{
    run, settle, tick, Protocol, CHUNK, PROTOCOLS,
};
use crate::services::dictation::live::LIVE_DRAIN_TIMEOUT;
use crate::services::dictation::DispatchGate;
use crate::services::polish::{HostedFixture, HostedModel, HostedReply};
use crate::services::repeat_paste::{Epoch, RepeatPaste};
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
            cancel(id, session, "recopy_gesture"),
        )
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

    /// History has one attempt for the one draft of the entry `id` and one for its final text.
    fn check_drafted(&self, id: &str) {
        let storage = self.app.state::<EchoStorage>();
        let db = std::path::PathBuf::from(storage.lock().unwrap().path().unwrap());
        assert_eq!(saved_corrections(&db, id)[0], "attempted complete");
        check_draft_and_final(&db, id);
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
    let request = tauri::webview::InvokeRequest {
        cmd: "confirm_live_dictation".into(),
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
async fn press_armed(f: &Fixture, id: &str) -> (String, Arc<AtomicBool>) {
    let app = f.app.handle();
    // Another test of this process may be delivering a text right now.
    let mut epoch = None;
    until(|| {
        epoch = Epoch::read(app);
        epoch.is_some()
    })
    .await;
    let mut held = None;
    let started = start_undecided_capture(&f.overlay, id, async |pending, capture| {
        RepeatPaste::arm(app, capture, &pending.reservation, epoch, |_, live| {
            held = Some(live);
            RepeatFocus::simulated(true, true, || true)
        });
        Ok(())
    });
    let session = started.await.unwrap().session_id;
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
            let service = f.app.state::<RepeatPaste>();
            if blocked {
                service.revoke(Some("one"));
            } else {
                assert!(service.claim("one").is_ok(), "the repeat was not armed");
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

/// Each draft of an app as it is handed over: the recording it belongs to, and its correction.
pub(super) type Drafts = mpsc::UnboundedReceiver<(String, Option<String>)>;

/// Lets recordings of `app` in pieces be corrected by `hosted` while the user speaks, and notes what
/// they hand over.
pub(super) fn take_drafts(
    app: &impl tauri::Manager<tauri::test::MockRuntime>,
    hosted: &HostedFixture,
) -> Drafts {
    // The app keeps its own settings, so they name the item the fixture uses.
    let storage = app.state::<EchoStorage>();
    let groq = ProviderId::GroqWhisperTurbo.as_str();
    storage.set_provider_key_saved(groq, true).unwrap();
    let revision = storage.read_settings().unwrap().revision;
    let slot = crate::providers::keys::GroqSlot::Speech;
    storage.select_groq(revision, slot, None).unwrap();
    assert!(app.manage(hosted.polish.clone()));
    let (taken, drafts) = mpsc::unbounded_channel();
    let asked = Mutex::new(std::collections::HashSet::new());
    assert!(
        app.manage(super::super::DraftConsumer(Box::new(move |intent| {
            assert!(
                asked.lock().unwrap().insert(intent.to_owned()),
                "asked twice"
            );
            let (taken, intent) = (taken.clone(), intent.to_owned());
            Arc::new(move |_, edit| {
                let edit = edit.map(|edit| edit.text().to_owned());
                let _ = taken.send((intent.clone(), edit));
            })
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

/// A live recording that is released after an edit of its draft, from its key press to its paste.
/// The overlay alone hears the speech, its edit and then the speech again, and the final text is
/// made of the speech.
pub(super) fn check_live_drafts<F: std::ops::Deref<Target = Fixture>>(start: impl FnOnce() -> F) {
    let mut left = None;
    run(async {
        let f = start();
        let logs = release_drafted(&f).await;
        left = Some((f, logs));
    });
    // The runtime of the recording has ended, and that waits until nobody tells the overlay any more.
    let (f, (told, elsewhere)) = left.unwrap();
    assert_eq!(*f.told.borrow(), told);
    assert!(
        elsewhere.lock().unwrap().is_empty(),
        "another window heard it"
    );
}

/// Answers what the overlay heard before the stop, and the log of the dashboard.
async fn release_drafted(f: &Fixture) -> (Vec<Value>, Arc<Mutex<Vec<Value>>>) {
    let hosted = HostedFixture::live(HostedModel::Gpt);
    let mut drafts = take_drafts(&f.app, &hosted);
    let sent = Arc::<Mutex<Vec<String>>>::default();
    let log = sent.clone();
    hosted.answer_with(move |text| {
        log.lock().unwrap().push(text.clone());
        async move { HostedReply::Edit(format!("Entonces {text}")) }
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
    let edit = format!("Entonces {TEXT}");
    let draft = drafts.recv().await.unwrap();
    assert_eq!(draft, ("one".into(), Some(edit.clone())));
    f.hears(2).await;
    peer.committed(0, HEARD).await;
    let told = f.hears(3).await;

    let job = &jobs.lock().unwrap()[0]["jobSequence"].clone();
    let names = json!({
        "live": true, "sessionId": session, "jobSequence": job, "dictationId": "one",
    });
    let revision = |at: usize| told[at]["draft"]["revision"].as_u64().unwrap();
    let activation = hosted.polish.ready().unwrap().activation();
    assert!(activation.is_some());
    check_told(&told[0], 1, revision(0), None, &names);
    check_told(&told[1], 2, revision(0), activation, &names);
    assert!(revision(2) > revision(0));
    assert_eq!(
        (&told[2]["ordinal"], &told[2]["text"]),
        (&json!(4), &json!(TEXT))
    );

    // What the provider was asked meanwhile, up to here.
    peer.send(Message::Ping("read".into())).await;
    while peer.socket.next().await.unwrap().unwrap() != Message::Pong("read".into()) {}
    let request = f.stop("one", &session);
    let release = f.release(&request);
    peer.audio(1).await;
    finish(&mut peer, 1, "").await;
    let result = release.await.unwrap().unwrap();
    assert_eq!(result.transcript.text, edit);
    assert_eq!(*sent.lock().unwrap(), [TEXT; 2]);
    assert!(drafts.try_recv().is_err(), "a late draft");
    f.check_drafted(&result.transcript.id);
    let proof = Fixture::proof(&request, &result);
    let claim = || (f.jobs()).claim_delivery("overlay", &proof, &edit, (true, true));
    assert_eq!((claim().is_some(), claim().is_some()), (true, false));
    f.check_ended();
    (told, elsewhere)
}

/// Speech recognition that hears the same words in every piece, and tells when it is asked.
struct Hears(&'static str, Arc<Notify>);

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
// changes nothing for the older one, and History has one row for each request.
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
        assert_eq!(*sent.lock().unwrap(), [TEXT; 2]);
        assert!(drafts.try_recv().is_err(), "a late draft");
        f.check_drafted(&result.transcript.id);
        let proof = Fixture::proof(&request, &result);
        let claim = || (f.jobs()).claim_delivery("overlay", &proof, &edit, (true, true));
        assert_eq!((claim().is_some(), claim().is_some()), (true, false));
        // A stale call of the first recording does nothing for the second.
        f.confirm("two", &session).await.unwrap_err();
        f.confirm("two", &newer).await.unwrap();
        f.capture
            .cancel(cancel("two", &newer, "user_cancelled"))
            .unwrap();
        f.confirm("two", &newer).await.unwrap_err();
        tick(Duration::from_secs(20)).await;
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert!(drafts.try_recv().is_err());
        left = Some((f, told, elsewhere));
    });
    // Nobody tells the overlay any more, because the runtime has ended.
    let (f, told, elsewhere) = left.unwrap();
    assert_eq!(*f.told.borrow(), told);
    assert!(elsewhere.lock().unwrap().is_empty());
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
        assert!(f.app.state::<RepeatPaste>().claim("one").is_ok());
        f.retire("one", &session).unwrap();
        f.confirm("one", &session).await.unwrap_err();
        tick(Duration::from_secs(20)).await;
        assert!(hosted.store.read_accounts().is_empty());
        assert!(drafts.try_recv().is_err());
        f.check_gone().await;
    });
}
