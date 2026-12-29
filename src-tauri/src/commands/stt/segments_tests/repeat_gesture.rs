//! A double tap in a recording that runs already, or that still starts: from the calls of the overlay
//! to the paste. The microphone, the focus, the clipboard and the providers are fakes.
use super::live::{finish, until, Fixture, SECOND};
use super::live_confirmation::{press_armed, Hears};
use super::*;
use crate::audio::{
    tests::fixtures::{owner, FakeBackend},
    AudioCapturePolicy, AudioLevel, CaptureErrorCode, CaptureIntent, CapturePhase, CapturePurpose,
    DesktopAudioCapture, StopCapture,
};
use crate::commands::audio_capture::{
    admit_repeat, answer_repeat, repeat_now, start_pressed_capture, start_undecided_capture,
    QueuedRepeat, RepeatReply,
};
use crate::platform::RepeatFocus;
use crate::services::dictation::live::tests::harness::{run, settle, tick, Peer, Protocol, Sent};
use crate::services::repeat_paste::{Epoch, FirstPress, RepeatPaste, RepeatPlatform};
use crate::services::runtime::{EchoErrorCode, EchoState};
use crate::services::transcript_delivery::DeliveryPlatform;
use crate::storage::{test_support::transcript, EchoStorage};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::cell::RefCell;
use tauri::Manager;

const HEARD: &str = "uno dos tres";
/// The text that History already has.
const SAVED: &str = "hello";

/// Every delivery of a process counts against a waiting repeat, those of other tests included. So
/// each test here runs in a process of its own. Answers whether this already is that process.
fn is_alone(test: &str) -> bool {
    const CHILD: &str = "ECHO_TEST_REPEAT_GESTURE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    let name = format!("commands::stt::segments::tests::repeat_gesture::{test}");
    let status = crate::test_support::clear_child_environment(&mut command)
        .env(CHILD, "1")
        .args(["--exact", &name, "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success());
    false
}

/// The clipboard and the field of the user. A text may reach them only after the recording is gone.
struct Board<'a> {
    capture: &'a DesktopAudioCapture,
    calls: RefCell<Vec<String>>,
}

impl<'a> Board<'a> {
    fn beside(capture: &'a DesktopAudioCapture) -> Self {
        Self {
            capture,
            calls: RefCell::default(),
        }
    }

    fn log(&self, call: String) {
        self.calls.borrow_mut().push(call);
    }

    fn assert_pasted_once(&self) {
        let publish = format!("publish {SAVED}");
        assert_eq!(
            *self.calls.borrow(),
            [&publish, "250", "paste", "150", "restore"]
        );
    }

    fn assert_untouched(&self) {
        assert!(self.calls.borrow().is_empty(), "{:?}", self.calls);
    }
}

impl DeliveryPlatform for Board<'_> {
    fn snapshot(&self) -> Result<String, ()> {
        unreachable!("a repeat reads the clipboard only while it publishes")
    }
    fn publish_protected(&self, _: &str) -> Result<u64, ()> {
        unreachable!("a repeat publishes with its own check")
    }
    fn paste(&self) -> Result<(), ()> {
        self.log("paste".into());
        Ok(())
    }
    fn restore_if_owned(&self, previous: &str, _: &str, _: u64) -> Result<(), ()> {
        assert_eq!(previous, "before");
        self.log("restore".into());
        Ok(())
    }
}

impl RepeatPlatform for Board<'_> {
    fn publish(&self, text: &str, live: impl Fn() -> bool) -> Result<(u64, Option<String>), ()> {
        assert!(!self.capture.has_reservation(), "the capture still runs");
        assert_eq!(self.capture.snapshot().unwrap().artifact_count, 0);
        assert!(live());
        self.log(format!("publish {text}"));
        Ok((1, Some("before".into())))
    }
    fn owned(&self, _: &str, generation: u64) -> bool {
        generation == 1
    }
    fn same_generation(&self, generation: u64) -> bool {
        generation == 1
    }
}

type App = tauri::AppHandle<tauri::test::MockRuntime>;

/// A call of the overlay that Echo has taken. It is answered already or waits for a thread.
type Admitted = Result<RepeatReply, QueuedRepeat>;

/// Takes one call of the overlay that came in at `edge`, in the words that the renderer uses. The
/// focus moves on before the second press unless `keeps_focus`.
fn admit(app: &App, request: Value, keeps_focus: bool, edge: Instant) -> Admitted {
    let call = (serde_json::from_value(request).unwrap(), edge);
    admit_repeat(app, call, |_, _| {
        RepeatFocus::simulated(true, true, move || keeps_focus)
    })
}

/// A press that starts a recording now, with a field that is bound at once.
fn first_press(app: &App) -> FirstPress<'static> {
    FirstPress {
        edge: Instant::now(),
        epoch: Epoch::read(app),
        observe: Box::new(|_, _| RepeatFocus::simulated(true, true, || true)),
    }
}

/// The reply to a call, whose turn comes only now if it waits for one.
fn reply(app: &App, board: &Board<'_>, admitted: Admitted) -> Value {
    let reply = admitted.unwrap_or_else(|queued| {
        answer_repeat(
            app,
            queued,
            board,
            |wait| board.log(wait.as_millis().to_string()),
            #[cfg(target_os = "macos")]
            |_| {},
        )
    });
    json!(reply)
}

/// Puts a text into History, which a second press repeats from then on.
fn save(storage: &EchoStorage, id: &str) {
    let now = storage.current_timestamp().unwrap();
    storage.append_transcript(transcript(id, &now)).unwrap();
}

impl Fixture {
    /// An app with one text in History and a fake for each way a recording can be heard.
    fn repeating(live: bool) -> Self {
        Self::repeating_within(live, AudioCapturePolicy::default().operation_timeout)
    }

    /// The same with an `operation_timeout` of the capture.
    fn repeating_within(live: bool, operation_timeout: Duration) -> Self {
        let limits = AudioCapturePolicy {
            minimum_capture_duration: Duration::ZERO,
            minimum_sample_count: 0,
            operation_timeout,
            ..Default::default()
        };
        let device = FakeBackend::continuous();
        let f = Fixture::within(limits, device, Protocol::Json, live, |app| {
            app.manage(RepeatPaste::default());
            if !live {
                let speech = Hears(HEARD, Arc::default());
                app.manage(Arc::new(speech) as Arc<dyn SegmentProvider>);
            }
        });
        save(&f.app.state::<EchoStorage>(), "saved");
        f
    }

    fn board(&self) -> Board<'_> {
        Board::beside(&self.capture)
    }

    /// One call of the overlay and its reply.
    fn gesture(&self, board: &Board<'_>, request: Value) -> Value {
        self.gesture_over(board, request, true)
    }

    /// The same, with the focus moving on before the second press unless `keeps_focus`.
    fn gesture_over(&self, board: &Board<'_>, request: Value, keeps_focus: bool) -> Value {
        self.gesture_at(board, request, keeps_focus, Instant::now())
    }

    /// The same for a call that came in at `edge` and is answered only now.
    fn gesture_at(
        &self,
        board: &Board<'_>,
        request: Value,
        keeps_focus: bool,
        edge: Instant,
    ) -> Value {
        let app = self.app.handle();
        reply(app, board, admit(app, request, keeps_focus, edge))
    }

    /// Starts `one` with its `first` press. `meanwhile` runs before the microphone opens.
    async fn press_first(
        &self,
        first: FirstPress<'_>,
        meanwhile: impl AsyncFnOnce(),
    ) -> Result<String, CaptureErrorCode> {
        let start = start_pressed_capture(&self.overlay, "one", Some(first), async |_, _| {
            meanwhile().await;
            Ok(())
        });
        let started = start.await.map(|session| session.session_id);
        started.map_err(|refused| refused.code)
    }

    /// The device fails while the capture is busy, which goes on only once the answer is dropped.
    async fn fail_while_busy(&self) -> std::sync::mpsc::Sender<()> {
        let (busy, go_on) = self.hold_capture("stream_error", |_| ());
        self.input.report([cpal::ErrorKind::Xrun]);
        until(|| busy.try_recv().is_ok()).await;
        self.input.report([cpal::ErrorKind::DeviceNotAvailable]);
        go_on
    }

    /// The same, but the capture goes on right after a second press has taken the recording away.
    async fn fail_before_the_claim(&self) {
        let go_on = self.fail_while_busy().await;
        let capture = self.capture.clone();
        std::thread::spawn(move || {
            while capture.has_reservation() {
                std::thread::yield_now();
            }
            drop(go_on);
        });
    }

    /// Finishes `id` without a word to send, so its intent can be used again.
    async fn end_unheard(&self, id: &str, session: &str) {
        let own = StopCapture {
            owner: owner("overlay"),
            intent_id: id.into(),
            session_id: session.into(),
        };
        self.capture.stop(own).unwrap();
        self.dictations().cancel_session(id, Some(session));
        until(|| self.dictations().entries.lock().unwrap().is_empty()).await;
    }

    /// A job of `one` that belongs to another recording. It starts and fails.
    fn foreign_job_of_the_same_intent(&self) {
        let request = JobRequest {
            intent_id: "one".into(),
            artifact_intent_id: "one".into(),
            ..request()
        };
        let job = self.jobs().admit_initial(request, settings()).unwrap();
        self.jobs().complete_failure(&job).unwrap();
    }

    /// Records `one` for longer than any gesture lasts, until some of it was heard.
    async fn record(&self, live: bool) -> (String, Option<Peer>) {
        let session = self.press("one").await;
        if !live {
            self.speak(2 * SECOND);
            self.input.feed_samples(&self.capture, &vec![0.; SECOND]);
            self.hears(1).await;
            self.capture.advance_time(Duration::from_secs(60));
            return (session, None);
        }
        self.confirm("one", &session).await.unwrap();
        let mut peer = self.connect().await;
        self.speak(SECOND);
        peer.audio(9).await;
        peer.interim(0, HEARD).await;
        self.shows(HEARD).await;
        self.capture.advance_time(Duration::from_secs(60));
        (session, Some(peer))
    }

    /// Nothing of `one` is left, History still has its `saved` texts, and nobody finished it.
    async fn assert_discarded(&self, peer: Option<Peer>, saved: u64) {
        if let Some(mut peer) = peer {
            peer.finalized(0, "demasiado tarde").await;
            let rest = peer.rest().await;
            assert!(rest.iter().all(|sent| *sent == Sent::Close), "{rest:?}");
        }
        tick(Duration::from_secs(20)).await;
        until(|| self.dictations().entries.lock().unwrap().is_empty()).await;
        self.check_ended();
        assert_eq!(self.history(), saved);
        assert!(!self.states("one").contains(&"completed".into()));
    }
}

fn call(action: &str, session: Option<&str>, gesture: &str) -> Value {
    let mut call = json!({ "action": action, "intentId": "one", "gestureId": gesture });
    if let Some(session) = session {
        call["sessionId"] = session.into();
    }
    call
}

// Keep: a double tap wins over a recording of any length. That recording is gone before the saved
// text is published, the text is pasted once, and nothing of the recording is ever finished.
#[test]
fn a_double_tap_in_a_long_recording_discards_it_and_repeats_once() {
    if !is_alone("a_double_tap_in_a_long_recording_discards_it_and_repeats_once") {
        return;
    }
    for (live, is_staged) in [(true, true), (true, false), (false, true), (false, false)] {
        run(async {
            let f = Fixture::repeating(live);
            let board = f.board();
            let (session, mut peer) = f.record(live).await;
            let own = |action| call(action, Some(&session), "g1");
            assert_eq!(f.gesture(&board, own("arm")), "armed");
            if is_staged {
                assert_eq!(f.gesture(&board, own("stage")), "staged");
                if let Some(peer) = &mut peer {
                    // The provider is not asked for a final text yet.
                    peer.expect_nothing_for(Duration::from_millis(600)).await;
                }
                assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Recording);
            }
            board.assert_untouched();
            assert_eq!(f.gesture(&board, own("claim")), "pasted");
            board.assert_pasted_once();
            for late in ["claim", "stage", "arm"] {
                assert_eq!(f.gesture(&board, own(late)), "cancelled", "{late}");
            }
            f.confirm("one", &session).await.unwrap_err();
            f.assert_discarded(peer, 1).await;
            assert_eq!(f.status(), (EchoState::Idle, None, false));
            board.assert_pasted_once();
            // The next recording is an ordinary one.
            let next = f.press("two").await;
            assert_eq!(f.capture.snapshot().unwrap().session_id, Some(next));
        });
    }
}

// Keep: a single short tap closes the microphone at once and its commit sends the recording once. A
// second press that comes after the commit takes nothing away from that text.
#[test]
fn a_staged_stop_is_transcribed_once_after_its_commit() {
    if !is_alone("a_staged_stop_is_transcribed_once_after_its_commit") {
        return;
    }
    for live in [true, false] {
        run(async {
            let f = Fixture::repeating(live);
            let board = f.board();
            let (session, mut peer) = f.record(live).await;
            let own = |action| call(action, Some(&session), "g1");
            assert_eq!(f.gesture(&board, own("arm")), "armed");
            assert_eq!(f.gesture(&board, own("stage")), "staged");
            tick(Duration::from_millis(500)).await;
            assert_eq!(f.history(), 1);
            let request = f.stop("one", &session);
            assert_eq!(f.gesture(&board, own("claim")), "cancelled");
            let release = f.release(&request);
            if let Some(peer) = &mut peer {
                peer.audio(1).await;
                finish(peer, 0, HEARD).await;
            }
            let result = release.await.unwrap().unwrap();
            assert_eq!(result.transcript.text, HEARD);
            assert_eq!(f.states("one"), ["transcribing", "completed"]);
            assert_eq!(f.history(), 2);
            board.assert_untouched();
            f.check_ended();
        });
    }
}

// Keep: a first tap can come while the microphone still opens. The stage discards that start and the
// second press may still use the proof of it, once.
#[test]
fn a_double_tap_during_the_start_uses_one_proof_of_the_discard() {
    if !is_alone("a_double_tap_during_the_start_uses_one_proof_of_the_discard") {
        return;
    }
    for (live, is_staged) in [(true, true), (true, false), (false, true), (false, false)] {
        run(async {
            let f = Fixture::repeating(live);
            let board = f.board();
            let start = start_undecided_capture(&f.overlay, "one", async |_, _| {
                assert_eq!(f.gesture(&board, call("arm", None, "g1")), "armed");
                assert_eq!(f.gesture(&board, call("arm", None, "g1")), "armed");
                if is_staged {
                    assert_eq!(f.gesture(&board, call("stage", None, "g1")), "discarded");
                }
                // No session is known yet, so a claim that names one is about something else.
                let forged = call("claim", Some("forged"), "g1");
                assert_eq!(f.gesture(&board, forged), "cancelled");
                board.assert_untouched();
                assert_eq!(f.gesture(&board, call("claim", None, "g1")), "pasted");
                assert_eq!(f.gesture(&board, call("claim", None, "g1")), "cancelled");
                Ok(())
            });
            let late = start.await.unwrap_err();
            assert_eq!(late.code, CaptureErrorCode::CaptureCancelled);
            board.assert_pasted_once();
            f.assert_discarded(None, 1).await;
            assert_eq!(f.status(), (EchoState::Idle, None, false));
            f.assert_untouched();
            // A second press can even overtake the start of its recording, which is refused then.
            let early = json!({ "intentId": "two" });
            assert_eq!(f.gesture(&board, early), "cancelled");
            let start = start_undecided_capture(&f.overlay, "two", async |_, _| Ok(()));
            let refused = start.await.unwrap_err();
            assert_eq!(refused.code, CaptureErrorCode::CaptureCancelled);
            board.assert_pasted_once();
        });
    }
}

// Keep: other work decides whether the second press repeats, never whether it discards its own
// recording, and that work goes on. The own work of the recording refuses nothing, not even the
// confirmation that comes after the first tap.
#[test]
fn only_the_work_of_others_refuses_the_repeat_and_it_survives() {
    if !is_alone("only_the_work_of_others_refuses_the_repeat_and_it_survives") {
        return;
    }
    for live in [true, false] {
        for case in ["before", "between", "over", "own"] {
            run(async {
                let f = Fixture::repeating(live);
                let board = f.board();
                let foreign = (case == "before").then(|| f.older_job("older"));
                let (session, peer) = if live && case == "own" {
                    (f.press("one").await, None)
                } else {
                    f.record(live).await
                };
                let own = |action| call(action, Some(&session), "g1");
                let armed = if foreign.is_some() { "busy" } else { "armed" };
                assert_eq!(f.gesture(&board, own("arm")), armed, "{case}");
                let foreign = match case {
                    "between" | "over" => Some(f.older_job("older")),
                    _ => foreign,
                };
                if case == "over" {
                    let jobs = f.jobs();
                    jobs.complete_success(foreign.as_ref().unwrap()).unwrap();
                }
                if case == "own" {
                    if live {
                        f.confirm("one", &session).await.unwrap();
                        settle().await;
                    } else {
                        f.speak(2 * SECOND);
                        f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
                        f.hears(2).await;
                    }
                }
                assert_eq!(f.gesture(&board, own("stage")), "staged", "{case}");
                let answer = f.gesture(&board, own("claim"));
                assert!(!f.capture.has_reservation(), "{case}");
                if case == "own" {
                    assert_eq!(answer, "pasted");
                    board.assert_pasted_once();
                } else {
                    assert_eq!(answer, "busy", "{case}");
                    board.assert_untouched();
                }
                drop(peer);
                tick(Duration::from_secs(20)).await;
                until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
                assert_eq!(f.history(), 1);
                if let Some(job) = foreign.filter(|_| case != "over") {
                    assert!(!f.jobs().is_cancelled(&job).unwrap(), "{case}");
                    assert!(f.jobs().complete_success(&job).unwrap(), "{case}");
                }
            });
        }
    }
}

// Keep: whatever is not proven repeats nothing. A gesture that Echo forgot or refuses still ends its
// recording, one that a newer gesture replaced touches nothing, and a stage that nobody decides ends
// by itself and submits nothing.
#[test]
fn an_unproven_gesture_never_pastes() {
    if !is_alone("an_unproven_gesture_never_pastes") {
        return;
    }
    for (case, answer) in [
        ("focus", "target_unavailable"),
        ("history", "history_unavailable"),
        ("revoked", "busy"),
        ("abandoned", "cancelled"),
        ("fault", "cancelled"),
        ("fault at the claim", "cancelled"),
        ("fault in pieces at the claim", "cancelled"),
        ("fault after the wait", "cancelled"),
        ("replaced", "cancelled"),
        ("another session", "cancelled"),
    ] {
        run(async {
            let live = case != "fault in pieces at the claim";
            let f = match case {
                "fault after the wait" => Fixture::repeating_within(live, Duration::from_secs(2)),
                _ => Fixture::repeating(live),
            };
            let board = f.board();
            let (session, peer) = f.record(live).await;
            let own = |action| call(action, Some(&session), "g1");
            let mut busy = None;
            if case == "another session" {
                let foreign = |action| call(action, Some("another"), "g1");
                for action in ["arm", "stage", "claim"] {
                    assert_eq!(f.gesture(&board, foreign(action)), answer, "{action}");
                }
            } else {
                let armed = f.gesture_over(&board, own("arm"), case != "focus");
                assert_eq!(armed, "armed");
                match case {
                    "history" => {
                        let changed = f.app.state::<EchoStorage>().delete_transcript("saved", 1);
                        changed.unwrap();
                    }
                    "revoked" => f.app.state::<RepeatPaste>().revoke(Some("one")),
                    "abandoned" => {
                        assert_eq!(f.gesture(&board, own("stage")), "staged");
                        f.capture.advance_time(Duration::from_secs(3));
                    }
                    "fault" => f
                        .input
                        .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]),
                    "fault at the claim" | "fault in pieces at the claim" => {
                        f.fail_before_the_claim().await
                    }
                    "fault after the wait" => busy = Some(f.fail_while_busy().await),
                    "replaced" => {
                        let newer = call("arm", Some(&session), "g2");
                        assert_eq!(f.gesture(&board, newer), "armed");
                        assert_eq!(f.gesture(&board, own("stage")), answer);
                    }
                    _ => {}
                }
                assert_eq!(f.gesture(&board, own("claim")), answer, "{case}");
            }
            board.assert_untouched();
            // The second press has its answer by now, whatever the capture still does.
            drop(busy);
            if matches!(case, "replaced" | "another session") {
                assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Recording);
                f.retire("one", &session).unwrap();
            }
            f.assert_discarded(peer, u64::from(case != "history")).await;
            // Words that nobody asked to discard end in an error, and so does a fault of the device.
            let shown = match case {
                "abandoned" => Some(EchoErrorCode::CaptureFailed),
                _ if case.starts_with("fault") => Some(EchoErrorCode::MicrophoneUnavailable),
                _ => None,
            };
            let state = shown.map_or(EchoState::Idle, |_| EchoState::Error);
            assert_eq!(f.status(), (state, shown, false), "{case}");
            board.assert_untouched();
        });
    }
}

// Keep: a claim or a stage that names another session proves nothing about this recording. It takes
// neither the gesture nor the recording away, whether that still runs or its stage discarded it.
#[test]
fn a_gesture_belongs_to_the_session_of_its_recording() {
    if !is_alone("a_gesture_belongs_to_the_session_of_its_recording") {
        return;
    }
    for is_discarded in [true, false] {
        run(async {
            let f = Fixture::repeating(true);
            let board = f.board();
            let (session, peer) = f.record(true).await;
            // The overlay may not know the session yet when the first press goes down.
            let named = (!is_discarded).then_some(session.as_str());
            assert_eq!(f.gesture(&board, call("arm", named, "g1")), "armed");
            if is_discarded {
                assert_eq!(f.gesture(&board, call("stage", None, "g1")), "discarded");
            } else {
                // This one has a session that a commit could finish, so its audio stays.
                assert_eq!(f.gesture(&board, call("stage", None, "g1")), "cancelled");
            }
            for action in ["stage", "claim"] {
                let forged = call(action, Some("another"), "g1");
                assert_eq!(f.gesture(&board, forged), "cancelled", "{action}");
            }
            board.assert_untouched();
            assert_eq!(f.capture.has_reservation(), !is_discarded);
            let claim = call("claim", Some(&session), "g1");
            assert_eq!(f.gesture(&board, claim), "pasted");
            board.assert_pasted_once();
            f.assert_discarded(peer, 1).await;
        });
    }
}

// Keep: the second press repeats into a field that was bound when it went down. A call that waited
// for its turn neither accepts a field that was bound meanwhile nor gives up one that was ready.
#[test]
fn a_queued_second_press_uses_only_a_field_bound_by_its_edge() {
    if !is_alone("a_queued_second_press_uses_only_a_field_bound_by_its_edge") {
        return;
    }
    for is_first in [true, false] {
        for is_bound in [true, false] {
            run(async {
                let f = Fixture::repeating(true);
                let board = f.board();
                // After the first press and before its field is bound.
                let mut early = None;
                let (session, claim) = if is_first {
                    let first = FirstPress {
                        observe: Box::new(|_, _| {
                            early = Some(Instant::now());
                            RepeatFocus::simulated(true, true, || true)
                        }),
                        ..first_press(f.app.handle())
                    };
                    let session = f.press_first(first, async || {}).await.unwrap();
                    let claim = json!({ "intentId": "one", "sessionId": &session });
                    (session, claim)
                } else {
                    let session = f.press("one").await;
                    let own = |action| call(action, Some(&session), "g1");
                    let pressed = Instant::now();
                    early = Some(Instant::now());
                    assert_eq!(f.gesture_at(&board, own("arm"), true, pressed), "armed");
                    let claim = own("claim");
                    (session, claim)
                };
                let edge = early.filter(|_| !is_bound).unwrap_or_else(Instant::now);
                std::thread::sleep(Duration::from_millis(320));
                let answer = f.gesture_at(&board, claim, true, edge);
                assert!(!f.capture.has_reservation());
                f.confirm("one", &session).await.unwrap_err();
                if is_bound {
                    assert_eq!(answer, "pasted", "first: {is_first}");
                    board.assert_pasted_once();
                } else {
                    assert_eq!(answer, "target_unavailable", "first: {is_first}");
                    board.assert_untouched();
                }
                f.assert_discarded(None, 1).await;
            });
        }
    }
}

// Keep: a late second press ends the recording of its own first press or none. It never takes a
// newer recording of the same intent, nor one that a newer gesture is about, and both of those can
// still be repeated over.
#[test]
fn a_late_second_press_leaves_every_other_recording_alone() {
    if !is_alone("a_late_second_press_leaves_every_other_recording_alone") {
        return;
    }
    for case in ["armed again", "queued", "forgotten", "newer gesture"] {
        run(async {
            let f = Fixture::repeating(true);
            let board = f.board();
            let first = json!({ "intentId": "one" });
            let (session, late, edge) = if case == "newer gesture" {
                let (session, _) = press_armed(&f, "one").await;
                f.confirm("one", &session).await.unwrap();
                assert_eq!(f.gesture(&board, call("arm", None, "g1")), "armed");
                (session, first.clone(), Instant::now())
            } else {
                let (session, _) = press_armed(&f, "one").await;
                assert_eq!(f.gesture(&board, call("arm", None, "g1")), "armed");
                // The stop ends the gesture as well, and the intent is free at once.
                f.app.state::<RepeatPaste>().revoke(Some("one"));
                f.end_unheard("one", &session).await;
                if case == "queued" {
                    // Too late for its own recording, it does not keep the intent from the next one.
                    let late = call("claim", None, "g1");
                    assert_eq!(f.gesture(&board, late), "cancelled");
                }
                let edge = Instant::now();
                let session = match case {
                    "forgotten" => f.press("one").await,
                    _ => press_armed(&f, "one").await.0,
                };
                match case {
                    "queued" => (session, first.clone(), edge),
                    _ => (session, call("claim", None, "g1"), Instant::now()),
                }
            };
            assert_eq!(
                f.gesture_at(&board, late, true, edge),
                "cancelled",
                "{case}"
            );
            board.assert_untouched();
            let now = f.capture.snapshot().unwrap();
            assert_eq!(now.session_id, Some(session), "{case}");
            assert_eq!(now.phase, CapturePhase::Recording);
            let own = match case {
                "newer gesture" => call("claim", None, "g1"),
                "forgotten" => {
                    assert_eq!(f.gesture(&board, call("arm", None, "g2")), "armed");
                    call("claim", None, "g2")
                }
                _ => first,
            };
            assert_eq!(f.gesture(&board, own), "pasted", "{case}");
            board.assert_pasted_once();
            f.assert_discarded(None, 1).await;
        });
    }
}

// Keep: a first press counts once. Told again it neither looks at the field or at History anew nor
// gets more time, and one that is older than the gesture that Echo knows replaces nothing.
#[test]
fn a_first_press_that_comes_again_changes_nothing() {
    if !is_alone("a_first_press_that_comes_again_changes_nothing") {
        return;
    }
    for (case, again, answer) in [
        ("focus", "armed", "target_unavailable"),
        ("history", "armed", "history_unavailable"),
        ("time", "armed", "cancelled"),
        ("revoked", "cancelled", "busy"),
        ("replaced", "cancelled", "pasted"),
        ("older", "cancelled", "pasted"),
        ("replaced very often", "cancelled", "pasted"),
    ] {
        run(async {
            let f = Fixture::repeating(true);
            let board = f.board();
            let session = f.press("one").await;
            let own = |action: &str, gesture: &str| call(action, Some(&session), gesture);
            let before = Instant::now();
            assert_eq!(
                f.gesture_over(&board, own("arm", "g1"), case != "focus"),
                "armed"
            );
            let mut repeated = own("arm", "g1");
            let mut newest = "g1".to_owned();
            let mut edge = Instant::now();
            let too_late = edge + Duration::from_millis(1250);
            match case {
                "history" => save(&f.app.state::<EchoStorage>(), "newer"),
                "revoked" => f.app.state::<RepeatPaste>().revoke(Some("one")),
                "replaced" => {
                    newest = "g2".into();
                    assert_eq!(f.gesture(&board, own("arm", &newest)), "armed");
                }
                "replaced very often" => {
                    // Echo refuses further gestures before it forgets an older one.
                    let mut ids = (2..=50).map(|id| format!("g{id}"));
                    let refused = ids.find(|id| {
                        let is_refused = f.gesture(&board, own("arm", id)) == "cancelled";
                        if !is_refused {
                            newest.clone_from(id);
                        }
                        is_refused
                    });
                    let refused = refused.expect("Echo still knows 49 older gestures");
                    assert_eq!(f.gesture(&board, own("claim", &refused)), "cancelled");
                    assert!(f.capture.has_reservation());
                }
                "older" => {
                    repeated = own("arm", "g0");
                    edge = before;
                }
                _ => {}
            }
            assert_eq!(f.gesture_at(&board, repeated, true, edge), again, "{case}");
            let edge = if case == "time" {
                too_late
            } else {
                Instant::now()
            };
            let claim = own("claim", &newest);
            assert_eq!(f.gesture_at(&board, claim, true, edge), answer, "{case}");
            assert!(!f.capture.has_reservation(), "{case}");
            match answer {
                "pasted" => board.assert_pasted_once(),
                _ => board.assert_untouched(),
            }
            f.assert_discarded(None, 1 + u64::from(case == "history"))
                .await;
        });
    }
}

// Keep: the second press of a start never leaves its microphone open. That holds wherever its call
// meets that start, however long the call then waits, and also when Echo is busy and pastes nothing.
#[test]
fn a_second_press_always_ends_the_start_that_it_belongs_to() {
    if !is_alone("a_second_press_always_ends_the_start_that_it_belongs_to") {
        return;
    }
    let second = || json!({ "intentId": "one" });
    for is_busy in [false, true] {
        for case in ["ahead", "with the reservation", "older edge", "late turn"] {
            run(async {
                let f = Fixture::repeating(true);
                let (app, board) = (f.app.handle(), f.board());
                let older = is_busy.then(|| f.older_job("older"));
                let edge = Instant::now();
                let (started, answer) = match case {
                    "ahead" => {
                        let waiting = admit(app, second(), true, edge);
                        let started = f.press_first(first_press(app), async || {}).await;
                        (started, reply(app, &board, waiting))
                    }
                    "with the reservation" => {
                        let mut pressed = None;
                        let reserved = RepeatPaste::reserve(app, first_press(app), || {
                            let intent = CaptureIntent {
                                intent_id: "one".into(),
                                purpose: CapturePurpose::PushToTalk,
                            };
                            let reservation = f.capture.reserve(owner("overlay"), intent);
                            let (app, capture) = (app.clone(), f.capture.clone());
                            let (told, answered) = std::sync::mpsc::channel();
                            std::thread::spawn(move || {
                                let board = Board::beside(&capture);
                                let waiting = admit(&app, second(), true, Instant::now());
                                let answer = reply(&app, &board, waiting);
                                board.assert_untouched();
                                told.send(answer).unwrap();
                            });
                            // It waits until its first press is known.
                            let early = answered.recv_timeout(Duration::from_millis(100));
                            assert!(early.is_err(), "{early:?}");
                            pressed = Some(answered);
                            reservation
                        });
                        let answer = pressed.unwrap().recv().unwrap();
                        let begun = f.capture.begin(reserved.unwrap());
                        let started = begun.map(|session| session.session_id);
                        (started.map_err(|refused| refused.code), answer)
                    }
                    "older edge" => {
                        let started = f.press_first(first_press(app), async || {}).await;
                        (started, f.gesture_at(&board, second(), true, edge))
                    }
                    _ => {
                        let mut waiting = None;
                        let meanwhile = async || {
                            waiting = Some(admit(app, second(), true, Instant::now()));
                        };
                        let started = f.press_first(first_press(app), meanwhile).await;
                        (started, reply(app, &board, waiting.unwrap()))
                    }
                };
                assert!(!f.capture.has_reservation(), "{case}");
                let expected = match case {
                    "ahead" => "cancelled",
                    _ if is_busy => "busy",
                    // The field was bound only after that press.
                    "with the reservation" | "older edge" => "target_unavailable",
                    _ => "pasted",
                };
                assert_eq!(answer, expected, "{case}");
                if expected == "pasted" {
                    board.assert_pasted_once();
                } else {
                    board.assert_untouched();
                }
                match started {
                    Ok(session) => {
                        f.confirm("one", &session).await.unwrap_err();
                    }
                    Err(refused) => assert_eq!(refused, CaptureErrorCode::CaptureCancelled),
                }
                until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
                assert_eq!(f.capture.snapshot().unwrap().artifact_count, 0);
                assert_eq!(f.history(), 1);
                f.assert_untouched();
                if let Some(job) = older {
                    assert!(f.jobs().complete_success(&job).unwrap(), "{case}");
                }
                // The next recording is an ordinary one.
                let next = f.press("two").await;
                assert_eq!(f.capture.snapshot().unwrap().session_id, Some(next));
            });
        }
    }
}

// Keep: a stage is for the gesture and the recording that it came for, and only as long as that
// gesture lasts. One whose turn comes later leaves the recording alone, whatever has the same names
// by then and however late the timer of the gesture is.
#[test]
fn a_stage_acts_only_in_time_and_for_its_own_gesture() {
    if !is_alone("a_stage_acts_only_in_time_and_for_its_own_gesture") {
        return;
    }
    run(async {
        // The timers of Echo stand still as well, so no gesture ends by its own.
        tauri::async_runtime::set(tokio::runtime::Handle::current());
        let (arm, stage) = (|| call("arm", None, "g1"), || call("stage", None, "g1"));
        for case in ["reused", "late turn", "late call"] {
            let f = Fixture::repeating(true);
            let (app, board) = (f.app.handle(), f.board());
            let mut waiting = None;
            let start = start_undecided_capture(&f.overlay, "one", async |_, _| {
                assert_eq!(f.gesture(&board, arm()), "armed");
                waiting = Some(admit(app, stage(), true, Instant::now()));
                Ok(())
            });
            let session = start.await.unwrap().session_id;
            let waiting = waiting.unwrap();
            if case == "reused" {
                f.app.state::<RepeatPaste>().revoke(Some("one"));
                f.end_unheard("one", &session).await;
                let next = start_undecided_capture(&f.overlay, "one", async |_, _| {
                    assert_eq!(f.gesture(&board, arm()), "armed");
                    assert_eq!(reply(app, &board, waiting), "cancelled");
                    assert!(f.capture.has_reservation(), "the next start was canceled");
                    assert_eq!(f.gesture(&board, stage()), "discarded");
                    Ok(())
                });
                let discarded = next.await.unwrap_err();
                assert_eq!(discarded.code, CaptureErrorCode::CaptureCancelled);
            } else {
                std::thread::sleep(Duration::from_millis(1_300));
                let late = match case {
                    "late turn" => reply(app, &board, waiting),
                    _ => f.gesture(&board, stage()),
                };
                assert_eq!(late, "cancelled", "{case}");
                assert_eq!(f.gesture(&board, arm()), "cancelled", "{case}");
                assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Recording);
                // The second press comes too late to repeat and still ends its recording.
                let claim = call("claim", Some(&session), "g1");
                assert_eq!(f.gesture(&board, claim), "cancelled", "{case}");
                f.confirm("one", &session).await.unwrap_err();
            }
            assert!(!f.capture.has_reservation(), "{case}");
            board.assert_untouched();
            f.assert_discarded(None, 1).await;
        }
        // A gesture ends by itself once its time is over, counted from its press.
        let f = Fixture::repeating(true);
        f.press("one").await;
        let mut held = None;
        let pressed = Instant::now() - Duration::from_millis(1_200);
        let request = (serde_json::from_value(arm()).unwrap(), pressed);
        let _ = admit_repeat(f.app.handle(), request, |_, live| {
            held = Some(live);
            RepeatFocus::simulated(true, true, || true)
        });
        settle().await;
        tick(Duration::from_millis(100)).await;
        assert!(!held.unwrap().load(Ordering::Acquire));
    });
}

// Keep: a stage can also wait behind other work of the capture, for longer than its gesture. When its
// turn comes then, the microphone stays open, no countdown starts, and the recording goes on until its
// own stop or second press.
#[test]
fn a_stage_that_the_capture_gets_to_late_changes_nothing() {
    if !is_alone("a_stage_that_the_capture_gets_to_late_changes_nothing") {
        return;
    }
    run(async {
        // The timers of Echo stand still as well, so only the time limit itself can end a gesture.
        tauri::async_runtime::set(tokio::runtime::Handle::current());
        for case in ["in time", "expired", "revoked", "replaced", "claimed"] {
            let f = Fixture::repeating(true);
            let (app, board) = (f.app.handle(), f.board());
            let session = f.press("one").await;
            let own = |action, gesture| call(action, Some(&session), gesture);
            let is_open = || {
                f.capture.recording_level_current(&AudioLevel {
                    intent_id: "one".into(),
                    session_id: session.clone(),
                    generation: f.capture.last_generation(),
                    sequence: 1,
                    measured_at_ms: 0,
                    level: 0.5,
                })
            };
            let (busy, go_on) = f.hold_capture("stream_error", |_| ());
            f.input.report([cpal::ErrorKind::Xrun]);
            until(|| busy.try_recv().is_ok()).await;

            assert_eq!(f.gesture(&board, own("arm", "g1")), "armed");
            let waiting = admit(app, own("stage", "g1"), true, Instant::now());
            let sent = f.capture.requests();
            let stage = {
                let (app, capture) = (app.clone(), f.capture.clone());
                std::thread::spawn(move || reply(&app, &Board::beside(&capture), waiting))
            };
            let queued_by = Instant::now() + Duration::from_secs(10);
            while f.capture.requests() == sent {
                assert!(
                    Instant::now() < queued_by,
                    "the stage never got to the capture"
                );
                std::thread::yield_now();
            }
            let mut claim = None;
            match case {
                "expired" => std::thread::sleep(Duration::from_millis(1_300)),
                "revoked" => f.app.state::<RepeatPaste>().revoke(Some("one")),
                "replaced" => assert_eq!(f.gesture(&board, own("arm", "g2")), "armed"),
                "claimed" => claim = Some(admit(app, own("claim", "g1"), true, Instant::now())),
                _ => {}
            }
            assert!(is_open(), "{case}");
            drop(go_on);
            let answer = stage.join().unwrap();
            let is_staged = case == "in time";
            let expected = if is_staged { "staged" } else { "cancelled" };
            assert_eq!(answer, expected, "{case}");
            assert_eq!(is_open(), !is_staged, "{case}");

            if case == "replaced" {
                assert_eq!(f.gesture(&board, own("stage", "g2")), "staged");
                assert!(!is_open());
                claim = Some(admit(app, own("claim", "g2"), true, Instant::now()));
            }
            if let Some(claim) = claim {
                assert_eq!(reply(app, &board, claim), "pasted", "{case}");
                board.assert_pasted_once();
            } else {
                if !is_staged {
                    // Longer than any stage lasts.
                    f.capture.advance_time(Duration::from_secs(60));
                    f.speak(SECOND);
                }
                let own = StopCapture {
                    owner: owner("overlay"),
                    intent_id: "one".into(),
                    session_id: session.clone(),
                };
                let recorded = f.capture.stop(own).unwrap();
                let heard = if is_staged { 0 } else { 1_000 };
                assert_eq!((recorded.duration_ms, recorded.interrupted), (heard, false));
                f.dictations().cancel_session("one", Some(&session));
                board.assert_untouched();
            }
            until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
            assert!(!f.capture.has_reservation(), "{case}");
            assert_eq!(f.history(), 1, "{case}");
        }
    });
}

// Keep: the stage of a recording that still starts discards it, so it can also come too late between
// its first check and the moment it takes the recording away. The recording then goes on, whether it
// has started meanwhile or not, and its own stop or second press still works.
#[test]
fn a_stage_of_a_start_that_loses_its_turn_discards_nothing() {
    if !is_alone("a_stage_of_a_start_that_loses_its_turn_discards_nothing") {
        return;
    }
    run(async {
        // The timers of Echo stand still as well, so only the time limit itself can end a gesture.
        tauri::async_runtime::set(tokio::runtime::Handle::current());
        let cases = ["in time", "expired", "revoked", "replaced", "claimed"];
        for (case, is_started) in cases
            .into_iter()
            .flat_map(|case| [(case, false), (case, true)])
        {
            let name = format!("{case}, started: {is_started}");
            let f = Fixture::repeating(true);
            let (app, board) = (f.app.handle(), f.board());
            // The stage of `g1` stops right before it asks the capture.
            let begin_stage = || {
                let (reached, at_gate) = std::sync::mpsc::channel();
                let (go_on, resumed) = std::sync::mpsc::channel::<()>();
                f.capture.before_recopy(move || {
                    reached.send(()).unwrap();
                    let _ = resumed.recv();
                });
                assert_eq!(f.gesture(&board, call("arm", None, "g1")), "armed");
                let waiting = admit(app, call("stage", None, "g1"), true, Instant::now());
                let (app, capture) = (app.clone(), f.capture.clone());
                let stage =
                    std::thread::spawn(move || reply(&app, &Board::beside(&capture), waiting));
                at_gate.recv_timeout(Duration::from_secs(10)).unwrap();
                (stage, go_on)
            };
            let end_stage = |(stage, go_on): (std::thread::JoinHandle<Value>, _), session| {
                let claim = |id| admit(app, call("claim", session, id), true, Instant::now());
                let mut second = None;
                match case {
                    "expired" => std::thread::sleep(Duration::from_millis(1_300)),
                    "revoked" => f.app.state::<RepeatPaste>().revoke(Some("one")),
                    "replaced" => {
                        assert_eq!(f.gesture(&board, call("arm", session, "g2")), "armed")
                    }
                    "claimed" => second = Some(claim("g1")),
                    _ => {}
                }
                drop(go_on);
                let is_done = case == "in time";
                let expected = if is_done { "discarded" } else { "cancelled" };
                assert_eq!(stage.join().unwrap(), expected, "{name}");
                assert_eq!(f.capture.has_reservation(), !is_done, "{name}");
                let answer = match case {
                    "expired" => return,
                    "in time" | "revoked" => claim("g1"),
                    "replaced" => claim("g2"),
                    _ => second.unwrap(),
                };
                // A revoked gesture still discards its recording and repeats nothing.
                let expected = if case == "revoked" { "busy" } else { "pasted" };
                assert_eq!(reply(app, &board, answer), expected, "{name}");
                assert!(!f.capture.has_reservation(), "{name}");
            };
            let mut stage = None;
            let start = start_undecided_capture(&f.overlay, "one", async |_, _| {
                let begun = begin_stage();
                if is_started {
                    stage = Some(begun);
                } else {
                    end_stage(begun, None);
                }
                Ok(())
            });
            let started = start.await.map(|session| session.session_id);
            assert_eq!(started.is_ok(), is_started || case == "expired", "{name}");
            if let Some(stage) = stage {
                end_stage(stage, started.as_deref().ok());
            }
            if case == "expired" {
                f.speak(SECOND);
                let session = started.unwrap();
                let own = StopCapture {
                    owner: owner("overlay"),
                    intent_id: "one".into(),
                    session_id: session.clone(),
                };
                let recorded = f.capture.stop(own).unwrap();
                assert_eq!((recorded.duration_ms, recorded.interrupted), (1_000, false));
                f.dictations().cancel_session("one", Some(&session));
            }
            if matches!(case, "expired" | "revoked") {
                board.assert_untouched();
            } else {
                board.assert_pasted_once();
            }
            until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
            assert_eq!(f.history(), 1, "{name}");
            // The next recording is an ordinary one.
            let next = f.press("two").await;
            assert_eq!(f.capture.snapshot().unwrap().session_id, Some(next));
        }
    });
}

// Keep: a first press is judged by what holds when its call comes in. The command never lets it wait
// for a thread, where other work could end meanwhile and pass for none. Echo is busy here, so the
// real command looks at no field.
#[test]
fn a_first_press_is_answered_before_other_work_can_end() {
    if !is_alone("a_first_press_is_answered_before_other_work_can_end") {
        return;
    }
    run(async {
        let f = Fixture::repeating(true);
        let board = f.board();
        let session = f.press("one").await;
        let own = |action| call(action, Some(&session), "g1");
        let older = f.older_job("older");
        let arm = serde_json::from_value(own("arm")).unwrap();
        let answer = repeat_now(f.app.handle().clone(), arm).now_or_never();
        assert_eq!(json!(answer.expect("the first press waited")), "busy");
        f.jobs().complete_success(&older).unwrap();
        save(&f.app.state::<EchoStorage>(), "newer");
        assert_eq!(f.gesture(&board, own("claim")), "busy");
        assert!(!f.capture.has_reservation());
        board.assert_untouched();
        f.assert_discarded(None, 2).await;
    });
}

// Keep: an intent does not make work its own. A job of another recording with the same intent
// refuses the repeat, also when it is over by the second press and also while no session is known.
#[test]
fn work_of_another_session_refuses_the_repeat_under_the_same_intent() {
    if !is_alone("work_of_another_session_refuses_the_repeat_under_the_same_intent") {
        return;
    }
    for is_starting in [true, false] {
        run(async {
            let f = Fixture::repeating(true);
            let board = f.board();
            let double_tap = |session: Option<&str>| {
                assert_eq!(f.gesture(&board, call("arm", session, "g1")), "armed");
                f.foreign_job_of_the_same_intent();
                assert_eq!(f.gesture(&board, call("claim", session, "g1")), "busy");
            };
            if is_starting {
                let start = start_undecided_capture(&f.overlay, "one", async |_, _| {
                    double_tap(None);
                    Ok(())
                });
                let late = start.await.unwrap_err();
                assert_eq!(late.code, CaptureErrorCode::CaptureCancelled);
            } else {
                let session = f.press("one").await;
                double_tap(Some(&session));
            }
            board.assert_untouched();
            f.assert_discarded(None, 1).await;
        });
    }
}

// Keep: a fresh double tap ends a recording that the local model is hearing right now. The answer
// that comes after that reaches neither the preview nor History, no further audio is sent for it, and
// the next recording runs in the same helper.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_double_tap_in_a_local_recording_drops_its_late_answer() {
    use super::super::execute;
    use super::local::{script, Fixture as Local, SUCCESS};
    use crate::commands::audio_capture::start_fixture_capture;
    use crate::services::runtime::EchoRuntime;
    use crate::storage::TranscriptionSource;
    use std::fs;
    if !is_alone("a_double_tap_in_a_local_recording_drops_its_late_answer") {
        return;
    }
    for is_staged in [true, false] {
        tauri::async_runtime::block_on(async {
            let root = tempfile::tempdir().unwrap();
            let named = |name: &str| root.path().join(name);
            let (hearing, release, runs) = (named("hearing"), named("release"), named("runs"));
            // The first run answers only once the test lets it.
            let answers = r"    printf 'EIPC\002\000\002\200";
            let waits = format!(
                r"    echo run >> '{}'
    if [ ! -f '{}' ]; then
        : > '{}'
        while [ ! -f '{}' ]; do /bin/sleep 0.01; done
        printf 'EIPC\002\000\002\200\004\000\000\000late'
        continue
    fi
{answers}",
                runs.display(),
                hearing.display(),
                hearing.display(),
                release.display()
            );
            assert_eq!(SUCCESS.matches(answers).count(), 1);
            let helper = named("fixture");
            script(&helper, &SUCCESS.replace(answers, &waits));
            let f = Local::new(root.path(), helper, None);
            f.guard_hosted();
            f.app.manage(RepeatPaste::default());
            save(&f.app.state::<EchoStorage>(), "saved");
            let history = || {
                let reopened = crate::storage::test_support::initialized(&f.db);
                reopened.list_history(10, None).unwrap().total_count
            };
            let runs = || fs::read_to_string(&runs).unwrap().lines().count();
            let speak = |seconds: usize| {
                for chunk in vec![0.2; seconds * SECOND].chunks(320) {
                    f.input.feed_samples(&f.capture, chunk);
                }
            };

            f.select(TranscriptionSource::Local);
            let session = start_fixture_capture(&f.overlay, "one").await.unwrap();
            speak(2);
            f.input.feed_samples(&f.capture, &vec![0.; SECOND]);
            wait_until(|| hearing.exists()).await;
            speak(1);
            f.capture.advance_time(Duration::from_secs(60));

            let board = Board::beside(&f.capture);
            let session = session.session_id;
            let tap = |action| {
                let request = call(action, Some(&session), "g1");
                let app = f.app.handle();
                reply(app, &board, admit(app, request, true, Instant::now()))
            };
            assert_eq!(tap("arm"), "armed");
            if is_staged {
                assert_eq!(tap("stage"), "staged");
            }
            assert!(!release.exists());
            assert_eq!(tap("claim"), "pasted");
            board.assert_pasted_once();
            let stop = StopCapture {
                owner: owner("overlay"),
                intent_id: "one".into(),
                session_id: session.clone(),
            };
            f.capture.stop(stop).unwrap_err();

            fs::write(&release, []).unwrap();
            wait_until(|| f.models.engine.status().state == "idle").await;
            let dictations = f.app.state::<CaptureDictations>();
            wait_until(|| dictations.idle_epoch(&f.app.state()).is_some()).await;
            assert!(dictations.entries.lock().unwrap().is_empty());
            assert!(f.partials.lock().unwrap().is_empty());
            assert_eq!((runs(), history()), (1, 1));
            let runtime = f.app.state::<EchoRuntime>();
            let now = runtime.desktop_snapshot().unwrap().snapshot;
            assert_eq!((now.state, now.last_error), (EchoState::Idle, None));

            let next = f.record("next", &[0.2; SECOND], false).await;
            let result = execute(f.app.handle(), &owner("overlay"), next.clone()).await;
            let result = result.unwrap();
            assert_eq!(result.transcript.text, "replaced");
            f.check(&next, &result, false);
            assert_eq!((runs(), history()), (2, 2));
            board.assert_pasted_once();
        });
    }
}
