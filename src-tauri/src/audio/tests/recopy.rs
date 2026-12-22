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
    capture.cancel_recopy(request("tap", None), || {}).unwrap();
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
