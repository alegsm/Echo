use super::fixtures::*;
use crate::audio::*;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

fn request(intent: &str, session: Option<&str>) -> CancelCapture {
    CancelCapture {
        owner: owner("overlay"),
        intent_id: intent.into(),
        session_id: session.map(str::to_owned),
        reason: "recopy_gesture",
    }
}

#[test]
fn only_recopy_waits_for_stream_drop_and_artifact_discard() {
    for gesture in [false, true] {
        let (mut backend, _) = FakeBackend::continuous();
        let (waiting, resume) = backend.block_drop();
        let drops = backend.drops();
        let capture = spawn_coordinator(backend, test_policy());
        let session = begin(&capture, owner("overlay"), "tap");
        let mut cancel = request("tap", Some(&session.session_id));
        let worker = capture.clone();
        let (done, response) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = if gesture {
                worker.cancel_recopy(cancel, || {})
            } else {
                cancel.reason = "user_cancelled";
                worker.cancel(cancel)
            };
            done.send(result).unwrap();
        });
        waiting.recv_timeout(WAIT).unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        if gesture {
            assert!(matches!(
                response.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            assert!(capture
                .cancel_recopy(request("tap", None), || panic!())
                .is_err());
        } else {
            // The old gesture used this same fire-and-forget path.
            response.recv_timeout(WAIT).unwrap().unwrap();
        }
        resume.send(()).unwrap();
        if gesture {
            response.recv_timeout(WAIT).unwrap().unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 1);
        }
        thread.join().unwrap();
        assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    }
}

#[test]
fn pre_begin_recopy_requires_a_live_reservation_and_rejects_late_begin() {
    let (backend, _) = FakeBackend::continuous();
    let opened = backend.opened.clone();
    let (capture, events) = spawn_with_events(backend, test_policy());
    let reserve = |id| capture.reserve(owner("overlay"), intent(id, CapturePurpose::PushToTalk));
    assert!(capture
        .cancel_recopy(request("missing", None), || panic!())
        .is_err());
    assert_eq!(
        reserve("missing").unwrap_err().code,
        CaptureErrorCode::CaptureCancelled
    );
    let first = reserve("tap").unwrap();
    assert!(capture
        .cancel_recopy(request("tap", Some("foreign")), || panic!())
        .is_err());
    // An intent can name another capture than the one that a gesture saw.
    let own = first.generation;
    assert!(capture
        .cancel_recopy_of(Some(own + 1), request("tap", None), || panic!())
        .is_err());
    // Whoever asks can still step back at the last moment. The capture then stays as it was.
    assert!(capture
        .cancel_recopy_of(Some(own), request("tap", None), || false)
        .is_err());
    assert!(capture.is_current(&first));
    capture
        .cancel_recopy_of(Some(own), request("tap", None), || true)
        .unwrap();
    let terminal = event_with_outcome(&events, "recopy_gesture");
    assert_eq!(terminal.phase, CapturePhase::Idle);
    assert_eq!(terminal.intent_id.as_deref(), Some("tap"));
    assert_eq!(terminal.session_id, None);
    let next = reserve("next").unwrap();
    assert!(capture
        .cancel_recopy(request("tap", None), || panic!())
        .is_err());
    assert_eq!(
        capture.begin(first).unwrap_err().code,
        CaptureErrorCode::CaptureCancelled
    );
    assert!(opened.lock().unwrap().is_empty());
    assert_eq!(capture.begin(next).unwrap().intent_id, "next");
}

#[test]
fn recopy_waits_for_late_open_and_refuses_failed_or_revoked_attempts() {
    for case in ["cancel", "newer", "owner_exit", "open_error"] {
        let (mut backend, opened, resume, drops) = FakeBackend::blocked();
        if case == "open_error" {
            backend.open_error = Some(CaptureErrorCode::DeviceUnavailable);
        }
        let capture = spawn_coordinator(backend, test_policy());
        let reserve = |id| {
            capture
                .reserve(owner("overlay"), intent(id, CapturePurpose::PushToTalk))
                .unwrap()
        };
        let tap = reserve("tap");
        let worker = capture.clone();
        let start = std::thread::spawn(move || worker.begin(tap));
        opened.recv_timeout(WAIT).unwrap();
        let worker = capture.clone();
        let (marked, claimed) = mpsc::channel();
        let cancel = std::thread::spawn(move || {
            worker.cancel_recopy(request("tap", None), || marked.send(()).unwrap())
        });
        claimed.recv_timeout(WAIT).unwrap();
        assert!(!capture.has_reservation());
        assert!(!cancel.is_finished());
        let newer = (case == "newer").then(|| reserve("next"));
        if case == "owner_exit" {
            capture.cleanup_owner(owner("overlay")).unwrap();
        }
        resume.send(()).unwrap();
        assert_eq!(cancel.join().unwrap().is_ok(), case == "cancel", "{case}");
        let failure = start.join().unwrap().unwrap_err();
        if case == "open_error" {
            assert_eq!(failure.code, CaptureErrorCode::DeviceUnavailable);
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        } else {
            assert_eq!(failure.code, CaptureErrorCode::CaptureCancelled);
            assert_eq!(drops.load(Ordering::Relaxed), 1);
        }
        assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
        if let Some(next) = newer {
            assert!(capture.is_current(&next));
        }
    }
}

#[test]
fn recopy_during_first_callback_wait_confirms_only_its_own_teardown() {
    let (backend, drops) = FakeBackend::immediate(PlayBehavior::NoCallback);
    let (playing, started) = mpsc::channel();
    let capture = observe_capture(
        backend,
        test_policy(),
        Arc::new(move |event| {
            if event.outcome == "play_returned" {
                playing.send(()).unwrap();
            }
        }),
    );
    let tap = capture
        .reserve(owner("overlay"), intent("tap", CapturePurpose::PushToTalk))
        .unwrap();
    let worker = capture.clone();
    let start = std::thread::spawn(move || worker.begin(tap));
    started.recv_timeout(WAIT).unwrap();
    capture.cancel_recopy(request("tap", None), || {}).unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    assert_eq!(
        start.join().unwrap().unwrap_err().code,
        CaptureErrorCode::CaptureCancelled
    );
}

#[test]
fn recopy_timeout_is_final_even_when_teardown_later_succeeds() {
    let (mut backend, _) = FakeBackend::continuous();
    let (waiting, resume) = backend.block_drop();
    let mut policy = test_policy();
    policy.operation_timeout = Duration::from_millis(500);
    let capture = spawn_coordinator(backend, policy);
    begin(&capture, owner("overlay"), "tap");
    let worker = capture.clone();
    let cancel = std::thread::spawn(move || worker.cancel_recopy(request("tap", None), || {}));
    waiting.recv_timeout(WAIT).unwrap();
    assert_eq!(cancel.join().unwrap().unwrap_err().stage, "actor_timeout");
    resume.send(()).unwrap();
    assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    assert!(capture
        .cancel_recopy(request("tap", None), || panic!())
        .is_err());
    assert_eq!(begin(&capture, owner("overlay"), "next").intent_id, "next");
}

#[test]
fn recopy_refuses_stopping_interrupted_and_sealed_audio_without_discarding_it() {
    for interrupted in [false, true] {
        let (mut backend, input) = FakeBackend::continuous();
        let (waiting, resume) = backend.block_drop();
        let capture = spawn_coordinator(backend, test_policy());
        let session = begin(&capture, owner("overlay"), "tap");
        input.feed(&capture, 0.3, 400);
        if interrupted {
            input.report([cpal::ErrorKind::DeviceNotAvailable]);
        }
        let request_stop = StopCapture {
            owner: owner("overlay"),
            intent_id: session.intent_id,
            session_id: session.session_id.clone(),
        };
        let worker = capture.clone();
        let stop = std::thread::spawn(move || worker.stop(request_stop));
        waiting.recv_timeout(WAIT).unwrap();
        let cancel =
            || capture.cancel_recopy(request("tap", Some(&session.session_id)), || panic!());
        assert!(cancel().is_err());
        resume.send(()).unwrap();
        assert_eq!(stop.join().unwrap().unwrap().interrupted, interrupted);
        assert!(cancel().is_err());
        assert_eq!(capture.snapshot().unwrap().artifact_count, 1);
    }
}

#[test]
fn revoked_play_with_latched_failure_still_cancels_but_cannot_prove_repeat() {
    for repeat in [true, false] {
        let (playing, started) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let (backend, drops) =
            FakeBackend::immediate(PlayBehavior::LatchedFailure(playing, release));
        let (capture, events) = spawn_with_events(backend, test_policy());
        let tap = capture
            .reserve(owner("overlay"), intent("tap", CapturePurpose::PushToTalk))
            .unwrap();
        let worker = capture.clone();
        let start = std::thread::spawn(move || worker.begin(tap));
        started.recv_timeout(WAIT).unwrap();
        let worker = capture.clone();
        let (marked, claimed) = mpsc::channel();
        let cancel = std::thread::spawn(move || {
            let mut tap = request("tap", None);
            if repeat {
                worker.cancel_recopy(tap, || marked.send(()).unwrap())
            } else {
                tap.reason = "user_cancelled";
                let result = worker.cancel(tap);
                marked.send(()).unwrap();
                result
            }
        });
        claimed.recv_timeout(WAIT).unwrap();
        resume.send(()).unwrap();
        assert_eq!(
            start.join().unwrap().unwrap_err().code,
            CaptureErrorCode::CaptureCancelled
        );
        assert_eq!(cancel.join().unwrap().is_err(), repeat);
        assert_eq!(
            event_with_outcome(&events, "cancelled_during_start").error,
            Some(CaptureErrorCode::CaptureCancelled)
        );
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    }
}

fn staged(session: &CaptureSessionMetadata) -> StopCapture {
    StopCapture {
        owner: owner("overlay"),
        intent_id: session.intent_id.clone(),
        session_id: session.session_id.clone(),
    }
}

fn outcomes(events: &Arc<Mutex<Vec<CaptureEvent>>>) -> Vec<&'static str> {
    let events = events.lock().unwrap();
    events.iter().map(|event| event.outcome).collect()
}

/// A capture on a stopped clock with 400 ms of sound, and how often its stream was dropped.
struct Recorded {
    capture: DesktopAudioCapture,
    input: FakeInput,
    events: Arc<Mutex<Vec<CaptureEvent>>>,
    drops: Arc<std::sync::atomic::AtomicUsize>,
    session: CaptureSessionMetadata,
}

fn recorded(policy: AudioCapturePolicy) -> Recorded {
    let (backend, input) = FakeBackend::continuous();
    let drops = backend.drops();
    let (capture, events) = spawn_with_events(backend, policy);
    capture.freeze_time();
    let session = begin(&capture, owner("overlay"), "tap");
    input.feed(&capture, 0.3, 400);
    capture.advance_time(Duration::from_millis(400));
    Recorded {
        capture,
        input,
        events,
        drops,
        session,
    }
}

// Keep: a first tap that may still become a repeat closes the microphone at once, and nothing of
// the recording is finished until the commit. The wait in between does not count as recorded time.
#[test]
fn a_staged_recording_closes_its_input_once_and_a_commit_finishes_what_was_said() {
    for too_short in [false, true] {
        let policy = AudioCapturePolicy {
            minimum_capture_duration: Duration::from_millis(if too_short { 500 } else { 0 }),
            maximum_capture_duration: Duration::from_secs(1),
            ..test_policy()
        };
        let Recorded {
            capture,
            input: _input,
            events,
            drops,
            session,
        } = recorded(policy);
        let level = AudioLevel {
            intent_id: session.intent_id.clone(),
            session_id: session.session_id.clone(),
            generation: capture.last_generation(),
            sequence: 1,
            measured_at_ms: 0,
            level: 0.5,
        };
        assert!(capture.recording_level_current(&level));
        let before = outcomes(&events);
        for _ in 0..2 {
            capture.stage(staged(&session), || true).unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            // Neither the limit of a recording nor its progress goes on without a microphone.
            capture.advance_time(Duration::from_millis(1_200));
        }
        assert!(!capture.recording_level_current(&level));
        assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
        assert_eq!(outcomes(&events), before);
        // The commit may come until the last moment of the stage.
        let stopped = capture.stop_after(Duration::from_millis(599), staged(&session));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        if too_short {
            assert_eq!(
                stopped.unwrap_err().code,
                CaptureErrorCode::RecordingTooShort
            );
            continue;
        }
        let metadata = stopped.unwrap();
        assert_eq!((metadata.duration_ms, metadata.interrupted), (400, false));
        assert_eq!(
            event_with_outcome(&events, "artifact_created").elapsed_ms,
            400
        );
        let again = capture.stop(staged(&session)).unwrap();
        assert_eq!(again.artifact_id, metadata.artifact_id);
        assert!(capture.stage(staged(&session), || true).is_err());
        let sealed = |outcome: &&&str| **outcome == "artifact_created";
        assert_eq!(outcomes(&events).iter().filter(sealed).count(), 1);
    }
}

// Keep: every way out of a stage but the commit discards the recording, and the stage ends by
// itself when nobody decides.
#[test]
fn a_staged_recording_that_is_not_committed_is_never_sealed() {
    for (case, outcome) in [
        ("repeated", "recopy_gesture"),
        ("canceled", "user_cancelled"),
        ("owner gone", "owner_exit"),
        ("abandoned", "stage_expired"),
        ("committed too late", "stage_expired"),
    ] {
        let Recorded {
            capture,
            input: _input,
            events,
            drops,
            session,
        } = recorded(test_policy());
        capture.stage(staged(&session), || true).unwrap();
        let mut cancel = request("tap", Some(&session.session_id));
        match case {
            "repeated" => capture.cancel_recopy(cancel, || {}).unwrap(),
            "canceled" => {
                cancel.reason = "user_cancelled";
                capture.cancel(cancel).unwrap();
            }
            "owner gone" => capture.cleanup_owner(owner("overlay")).unwrap(),
            "committed too late" => {
                let late = capture.stop_after(Duration::from_secs(3), staged(&session));
                assert_eq!(late.unwrap_err().code, CaptureErrorCode::SessionNotFound);
            }
            _ => {
                capture.advance_time(Duration::from_millis(2_999));
                assert!(capture.has_reservation());
                capture.advance_time(Duration::from_millis(1));
            }
        }
        assert_eq!(capture.snapshot().unwrap().artifact_count, 0, "{case}");
        let terminal = event_with_outcome(&events, outcome);
        assert_eq!(terminal.error, Some(CaptureErrorCode::CaptureCancelled));
        assert_eq!(drops.load(Ordering::Relaxed), 1, "{case}");
        assert!(!capture.has_reservation(), "{case}");
        assert!(capture.stop(staged(&session)).is_err(), "{case}");
        assert!(capture.stage(staged(&session), || true).is_err(), "{case}");
        assert!(!outcomes(&events).contains(&"artifact_created"), "{case}");
        assert_eq!(begin(&capture, owner("overlay"), "next").intent_id, "next");
    }
}

#[test]
fn a_stage_refuses_another_recording_and_leaves_faults_to_the_ordinary_stop() {
    let Recorded {
        capture,
        input,
        events,
        drops,
        session,
    } = recorded(test_policy());
    let own = || staged(&session);
    for foreign in [
        StopCapture {
            owner: owner("dashboard"),
            ..own()
        },
        StopCapture {
            intent_id: "another".into(),
            ..own()
        },
        StopCapture {
            session_id: "another".into(),
            ..own()
        },
    ] {
        assert!(capture.stage(foreign, || true).is_err());
        assert_eq!(drops.load(Ordering::Relaxed), 0);
    }
    // Neither does one whose gesture ended while it waited, and it starts no countdown.
    assert!(capture.stage(own(), || false).is_err());
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    capture.advance_time(Duration::from_secs(3));
    assert!(capture.has_reservation());
    input.report([cpal::ErrorKind::DeviceNotAvailable]);
    assert!(capture.stage(own(), || true).is_err());
    assert!(event_with_outcome(&events, "artifact_created").interrupted);
    assert!(capture.stop(own()).unwrap().interrupted);

    // The same for a fault that only closing the stream brings up.
    let (mut backend, input) = FakeBackend::continuous();
    let (closing, resume) = backend.block_drop();
    let capture = spawn_coordinator(backend, test_policy());
    let session = begin(&capture, owner("overlay"), "tap");
    input.feed(&capture, 0.3, 400);
    let (worker, request) = (capture.clone(), staged(&session));
    let stage = std::thread::spawn(move || worker.stage(request, || true));
    closing.recv_timeout(WAIT).unwrap();
    input.report([cpal::ErrorKind::DeviceNotAvailable]);
    resume.send(()).unwrap();
    assert!(stage.join().unwrap().is_err());
    assert!(capture.stop(staged(&session)).unwrap().interrupted);
}

// Keep: a fault that the device reported before the second press stays visible and refuses the
// repeat, whatever the capture comes to first once that press has taken the recording away. That
// also holds when the press has stopped waiting by then and another recording has begun.
#[test]
fn a_fault_before_the_second_press_is_shown_and_refuses_the_repeat() {
    for (next, held_in, is_late) in [
        ("the press", "segment_closed", false),
        ("the fault", "stream_error", false),
        ("the audio", "recording_progress", false),
        ("the press", "segment_closed", true),
        ("the fault", "stream_error", true),
    ] {
        let (backend, input) = FakeBackend::continuous();
        let drops = backend.drops();
        let events = Arc::<Mutex<Vec<CaptureEvent>>>::default();
        let (entered, holding) = mpsc::channel();
        let (resume, waiting) = mpsc::channel::<()>();
        let (seen, hold) = (events.clone(), Mutex::new(Some((entered, waiting))));
        let mut policy = test_policy();
        if is_late {
            policy.operation_timeout = Duration::from_secs(1);
        }
        let capture = observe_capture(
            backend,
            policy,
            Arc::new(move |event| {
                let is_held = event.outcome == held_in;
                seen.lock().unwrap().push(event);
                let hold = hold.lock().unwrap().take_if(|_| is_held);
                if let Some((entered, waiting)) = hold {
                    entered.send(()).unwrap();
                    let _ = waiting.recv();
                }
            }),
        );
        capture.freeze_time();
        begin(&capture, owner("overlay"), "tap");
        let clock = capture.clone();
        let mut advance = None;
        match next {
            "the press" => {
                input.append(&[0.2; 96_000]);
                input.append(&[0.; 48_000]);
            }
            "the fault" => input.report([cpal::ErrorKind::Xrun]),
            _ => {
                let second = Duration::from_secs(1);
                advance = Some(std::thread::spawn(move || clock.advance_time(second)));
            }
        }
        holding.recv_timeout(WAIT).unwrap();
        input.report([cpal::ErrorKind::DeviceNotAvailable]);
        let worker = capture.clone();
        let (marked, claimed) = mpsc::channel();
        let cancel = std::thread::spawn(move || {
            worker.cancel_recopy(request("tap", None), || marked.send(()).unwrap())
        });
        claimed.recv_timeout(WAIT).unwrap();
        assert!(!capture.has_reservation());
        let mut newer = None;
        let refused = if is_late {
            let refused = cancel.join().unwrap().unwrap_err();
            let next = intent("next", CapturePurpose::PushToTalk);
            newer = Some(capture.reserve(owner("overlay"), next).unwrap());
            resume.send(()).unwrap();
            refused
        } else {
            resume.send(()).unwrap();
            cancel.join().unwrap().unwrap_err()
        };
        assert_eq!(refused.stage == "actor_timeout", is_late, "{next}");
        if let Some(advance) = advance {
            advance.join().unwrap();
        }

        assert_eq!(capture.snapshot().unwrap().artifact_count, 0, "{next}");
        assert_eq!(drops.load(Ordering::Relaxed), 1, "{next}");
        let ended = |event: &&CaptureEvent| {
            event.phase == CapturePhase::Idle && event.intent_id.as_deref() == Some("tap")
        };
        let shown = {
            let events = events.lock().unwrap();
            let ended = events.iter().filter(ended);
            Vec::from_iter(ended.map(|event| (event.error, event.interrupted)))
        };
        let fault = Some(CaptureErrorCode::DeviceUnavailable);
        assert_eq!(shown, [(fault, true)], "{next}");
        assert!(!outcomes(&events).contains(&"artifact_created"), "{next}");
        let next = match newer {
            Some(newer) => capture.begin(newer).unwrap(),
            None => begin(&capture, owner("overlay"), "next"),
        };
        assert_eq!(next.intent_id, "next");
    }
}

#[test]
fn a_second_press_need_not_wait_for_its_stage() {
    let (mut backend, _) = FakeBackend::continuous();
    let (closing, resume) = backend.block_drop();
    let drops = backend.drops();
    let capture = spawn_coordinator(backend, test_policy());
    let session = begin(&capture, owner("overlay"), "tap");
    let (worker, request_stage) = (capture.clone(), staged(&session));
    let stage = std::thread::spawn(move || worker.stage(request_stage, || true));
    closing.recv_timeout(WAIT).unwrap();
    let worker = capture.clone();
    let (marked, claimed) = mpsc::channel();
    let cancel = std::thread::spawn(move || {
        worker.cancel_recopy(request("tap", None), || marked.send(()).unwrap())
    });
    claimed.recv_timeout(WAIT).unwrap();
    assert!(!cancel.is_finished(), "the stream is still open");
    resume.send(()).unwrap();
    cancel.join().unwrap().unwrap();
    let _ = stage.join().unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
}
