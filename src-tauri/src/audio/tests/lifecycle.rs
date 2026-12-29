use super::fixtures::*;
use super::live::route;
use crate::audio::*;
use crate::services::dictation::live::{queue, LiveInput};
use crate::services::dictation::AcceptDraft;
use crate::services::polish::{Correction, HostedFixture, HostedModel, Ready};
use futures_util::FutureExt;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn reports_busy_with_the_active_dictation_purpose() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::NoCallback);
    let coordinator = spawn_coordinator(backend, test_policy());
    coordinator
        .reserve(owner("orb"), intent("one", CapturePurpose::PushToTalk))
        .unwrap();

    let error = coordinator
        .reserve(owner("overlay"), intent("two", CapturePurpose::PushToTalk))
        .unwrap_err();

    assert_eq!(error.code, CaptureErrorCode::MicrophoneBusy);
    assert_eq!(error.active_purpose, Some(CapturePurpose::PushToTalk));
    assert!(error.retryable);
}

#[test]
fn cancel_before_reserve_tombstones_the_intent() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::NoCallback);
    let coordinator = spawn_coordinator(backend, test_policy());
    let capture_owner = owner("orb");
    coordinator
        .cancel(CancelCapture {
            owner: capture_owner.clone(),
            intent_id: "released".to_owned(),
            session_id: None,
            reason: "hotkey_released",
        })
        .unwrap();

    let error = coordinator
        .reserve(
            capture_owner,
            intent("released", CapturePurpose::PushToTalk),
        )
        .unwrap_err();

    assert_eq!(error.code, CaptureErrorCode::CaptureCancelled);
    assert_eq!(
        coordinator
            .reserve(owner("orb"), intent("released", CapturePurpose::PushToTalk),)
            .unwrap_err()
            .code,
        CaptureErrorCode::CaptureCancelled
    );
}

#[test]
fn cancel_before_reserve_survives_another_active_owner() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::NoCallback);
    let coordinator = spawn_coordinator(backend, test_policy());
    let active_owner = owner("overlay");
    coordinator
        .reserve(
            active_owner.clone(),
            intent("active", CapturePurpose::PushToTalk),
        )
        .unwrap();
    coordinator
        .cancel(CancelCapture {
            owner: owner("other-window"),
            intent_id: "delayed".to_owned(),
            session_id: None,
            reason: "user_cancelled",
        })
        .unwrap();
    coordinator
        .cancel(CancelCapture {
            owner: active_owner,
            intent_id: "active".to_owned(),
            session_id: None,
            reason: "user_cancelled",
        })
        .unwrap();

    assert_eq!(
        coordinator
            .reserve(
                owner("other-window"),
                intent("delayed", CapturePurpose::PushToTalk),
            )
            .unwrap_err()
            .code,
        CaptureErrorCode::CaptureCancelled
    );
}

#[test]
fn stale_backend_events_cannot_advance_or_fail_a_new_capture() {
    let backend = FakeBackend::sequence([
        PlayBehavior::Samples(vec![0.1; 32]),
        PlayBehavior::NoCallback,
    ]);
    let coordinator = spawn_coordinator(backend, test_policy());
    let capture_owner = owner("orb");
    let first = coordinator
        .reserve(
            capture_owner.clone(),
            intent("first", CapturePurpose::PushToTalk),
        )
        .unwrap();
    let stale_generation = first.generation;
    coordinator.begin(first).unwrap();
    coordinator
        .cancel(CancelCapture {
            owner: capture_owner.clone(),
            intent_id: "first".to_owned(),
            session_id: None,
            reason: "hotkey_released",
        })
        .unwrap();
    let second = coordinator
        .reserve(
            capture_owner.clone(),
            intent("second", CapturePurpose::PushToTalk),
        )
        .unwrap();
    let current_generation = second.generation;
    let pending_coordinator = coordinator.clone();
    let pending = std::thread::spawn(move || pending_coordinator.begin(second));
    std::thread::sleep(Duration::from_millis(20));

    coordinator.inject_backend_event(crate::audio::backend::BackendEvent::FirstCallback(
        stale_generation,
    ));
    coordinator.inject_backend_event(crate::audio::backend::BackendEvent::StreamError(
        stale_generation,
        CaptureErrorCode::StreamInvalidated,
    ));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!pending.is_finished());

    coordinator.inject_backend_event(crate::audio::backend::BackendEvent::FirstCallback(
        current_generation,
    ));
    assert_eq!(pending.join().unwrap().unwrap().intent_id, "second");
}

#[test]
fn cancel_during_open_invalidates_late_stream() {
    let (backend, open_started, release_open, drops) = FakeBackend::blocked();
    let coordinator = spawn_coordinator(backend, test_policy());
    let capture_owner = owner("orb");
    let reservation = coordinator
        .reserve(
            capture_owner.clone(),
            intent("slow", CapturePurpose::PushToTalk),
        )
        .unwrap();
    let begin_coordinator = coordinator.clone();
    let pending = std::thread::spawn(move || begin_coordinator.begin(reservation));
    open_started.recv_timeout(Duration::from_secs(10)).unwrap();

    coordinator
        .cancel(CancelCapture {
            owner: capture_owner,
            intent_id: "slow".to_owned(),
            session_id: None,
            reason: "hotkey_released",
        })
        .unwrap();
    release_open.send(()).unwrap();

    assert_eq!(
        pending.join().unwrap().unwrap_err().code,
        CaptureErrorCode::CaptureCancelled
    );
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

#[test]
fn first_callback_timeout_releases_capture() {
    let (backend, drops) = FakeBackend::immediate(PlayBehavior::NoCallback);
    let mut policy = test_policy();
    policy.first_callback_timeout = Duration::from_millis(30);
    let coordinator = spawn_coordinator(backend, policy);
    let reservation = coordinator
        .reserve(owner("orb"), intent("timeout", CapturePurpose::PushToTalk))
        .unwrap();

    let error = coordinator.begin(reservation).unwrap_err();

    assert_eq!(error.code, CaptureErrorCode::FirstCallbackTimeout);
    assert_eq!(coordinator.snapshot().unwrap().phase, CapturePhase::Idle);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

// Keep: the injected native clock seals retained audio at the cap and preserves identity.
#[test]
fn ten_minute_deadline_seals_and_manual_stop_retrieves_the_same_bundle() {
    let backend = FakeBackend::sequence([
        PlayBehavior::Samples(vec![0.2; 14_400]),
        PlayBehavior::Samples(vec![0.2; 14_400]),
    ]);
    let (capture, events) = spawn_with_events(backend, test_policy());
    capture.freeze_time();
    let session = begin(&capture, owner("overlay"), "deadline");
    capture.advance_time(Duration::from_secs(599));
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
    capture.advance_time(Duration::from_secs(1));
    let terminal = event_with_outcome(&events, "artifact_created");
    assert_eq!(terminal.intent_id.as_deref(), Some("deadline"));
    assert_eq!(
        terminal.session_id.as_deref(),
        Some(session.session_id.as_str())
    );
    assert_eq!(terminal.error, None);
    let json = serde_json::to_value(&terminal).unwrap();
    assert_eq!(json["elapsedMs"], 600_000);
    assert_eq!(json["limitMs"], 600_000);
    let next = begin(&capture, owner("overlay"), "next");
    let metadata = capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "deadline".into(),
            session_id: session.session_id.clone(),
        })
        .unwrap();
    assert_eq!(Some(metadata.artifact_id.clone()), terminal.artifact_id);
    let lease = capture
        .lease_artifact(owner("overlay"), metadata.artifact_id.clone())
        .unwrap();
    let audio = capture
        .read_artifact(owner("overlay"), metadata.artifact_id, lease.lease_id)
        .unwrap();
    assert!(audio.is_complete);
    assert!(audio.whole_wav().len() > 44);
    assert_eq!(
        capture.snapshot().unwrap().session_id,
        Some(next.session_id)
    );
    assert!(capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "foreign".into(),
            session_id: session.session_id,
        })
        .is_err());
}

// Keep: protected artifact capacity is rejected before hardware starts.
#[test]
fn exhausted_artifact_capacity_fails_before_play() {
    let (backend, drops) = FakeBackend::immediate(PlayBehavior::Samples(vec![0.2; 14_400]));
    let policy = AudioCapturePolicy {
        maximum_artifact_count: 0,
        ..test_policy()
    };
    let capture = spawn_coordinator(backend, policy);
    let reservation = capture
        .reserve(owner("overlay"), intent("full", CapturePurpose::PushToTalk))
        .unwrap();
    assert_eq!(
        capture.begin(reservation).unwrap_err().code,
        CaptureErrorCode::ArtifactCapacityReached
    );
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Idle);
}

#[test]
fn operation_timeout_and_shutdown_are_bounded_during_stuck_open() {
    let (backend, open_started, release_open, _) = FakeBackend::blocked();
    let mut policy = test_policy();
    policy.operation_timeout = Duration::from_secs(2);
    let coordinator = spawn_coordinator(backend, policy);
    let reservation = coordinator
        .reserve(owner("orb"), intent("stuck", CapturePurpose::PushToTalk))
        .unwrap();
    let pending = {
        let coordinator = coordinator.clone();
        std::thread::spawn(move || coordinator.begin(reservation))
    };
    open_started.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(pending.join().unwrap().unwrap_err().stage, "actor_timeout");
    assert_eq!(
        coordinator
            .reserve(owner("overlay"), intent("next", CapturePurpose::PushToTalk))
            .unwrap_err()
            .code,
        CaptureErrorCode::MicrophoneBusy
    );

    let started = std::time::Instant::now();
    coordinator.shutdown();
    assert!(started.elapsed() < Duration::from_secs(1));
    release_open.send(()).unwrap();
}

#[test]
fn failed_start_event_is_idle_and_carries_the_terminal_error() {
    let (coordinator, events) = spawn_with_events(
        FakeBackend::failing(CaptureErrorCode::StreamBuildFailed),
        test_policy(),
    );
    let reservation = coordinator
        .reserve(owner("orb"), intent("failure", CapturePurpose::PushToTalk))
        .unwrap();

    assert_eq!(
        coordinator.begin(reservation).unwrap_err().code,
        CaptureErrorCode::StreamBuildFailed
    );
    let failed = events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(failed.outcome, "start_failed");
    assert_eq!(failed.phase, CapturePhase::Idle);
    assert_eq!(failed.error, Some(CaptureErrorCode::StreamBuildFailed));
    assert_eq!(failed.last_error, failed.error);
}

#[test]
fn disabling_diagnostics_does_not_cancel_the_active_capture() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::Samples(vec![0.2; 64]));
    let coordinator = spawn_coordinator(backend, test_policy());
    coordinator.apply_diagnostics_setting(1, true).unwrap();
    let session = begin(&coordinator, owner("overlay"), "diagnostics-off");

    coordinator.apply_diagnostics_setting(2, false).unwrap();
    assert_eq!(
        coordinator.snapshot().unwrap().phase,
        CapturePhase::Recording
    );

    coordinator
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "diagnostics-off".to_owned(),
            session_id: Some(session.session_id),
            reason: "user_cancelled",
        })
        .unwrap();
}

#[test]
fn delayed_diagnostics_refresh_reads_the_latest_committed_setting() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::Samples(vec![0.2; 64]));
    let coordinator = spawn_coordinator(backend, test_policy());
    coordinator.apply_diagnostics_setting(1, true).unwrap();
    let session = begin(&coordinator, owner("overlay"), "latest-toggle");

    coordinator.inject_diagnostics_refresh();
    assert!(coordinator.diagnostics_active());
    coordinator
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "latest-toggle".to_owned(),
            session_id: Some(session.session_id),
            reason: "user_cancelled",
        })
        .unwrap();
}

#[test]
fn diagnostics_disabled_during_permission_wait_does_not_start_an_observer() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::Samples(vec![0.2; 64]));
    let coordinator = spawn_coordinator(backend, test_policy());
    coordinator.apply_diagnostics_setting(1, true).unwrap();
    let reservation = coordinator
        .reserve(
            owner("overlay"),
            intent("pending-permission", CapturePurpose::PushToTalk),
        )
        .unwrap();

    coordinator.apply_diagnostics_setting(2, false).unwrap();
    let session = coordinator.begin(reservation).unwrap();

    assert!(!coordinator.diagnostics_active());
    coordinator
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "pending-permission".to_owned(),
            session_id: Some(session.session_id),
            reason: "user_cancelled",
        })
        .unwrap();
}

// Keep: elapsed deadlines are independent of device rate and channel count.
#[test]
fn device_formats_remain_recording_until_600_seconds() {
    for (rate, channels) in [(16_000, 1), (96_000, 2), (96_000, 8)] {
        let (backend, input) = FakeBackend::continuous();
        let (capture, events) = spawn_with_events(
            backend.with_format(rate, channels),
            AudioCapturePolicy {
                minimum_capture_duration: Duration::ZERO,
                minimum_sample_count: 0,
                ..Default::default()
            },
        );
        capture.freeze_time();
        let session = begin(&capture, owner("overlay"), "format-cap");
        input.feed_samples(
            &capture,
            &vec![0.2; rate as usize * usize::from(channels) / 5],
        );
        capture.advance_time(Duration::from_secs(599));
        assert_eq!(
            capture.snapshot().unwrap().phase,
            CapturePhase::Recording,
            "{rate}/{channels}"
        );
        let progress = event_with_outcome(&events, "recording_progress");
        let json = serde_json::to_value(progress).unwrap();
        assert_eq!(json["elapsedMs"], 599_000);
        capture.advance_time(Duration::from_secs(1));
        let artifact = capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: "format-cap".into(),
                session_id: session.session_id,
            })
            .unwrap();
        assert!(artifact.byte_size > 44);
    }
}

// Keep: overflow retains every accepted sample and the recording remains transcribable.
#[test]
fn pcm_pool_exhaustion_preserves_audio_through_normal_stop() {
    for initial_overflow in [false, true] {
        let (backend, input) = FakeBackend::continuous();
        let (capture, events) = spawn_with_events(
            backend,
            AudioCapturePolicy {
                pcm_headroom: PcmHeadroom::Bytes(48_000 * 4),
                ..test_policy()
            },
        );
        capture.freeze_time();
        let session = begin(&capture, owner("overlay"), "overflow");
        if !initial_overflow {
            for _ in 0..540 {
                input.feed_samples(&capture, &vec![0.2; 48_000]);
            }
            capture.advance_time(Duration::from_secs(540));
        }
        input.feed_samples(&capture, &vec![0.2; 48_000 * 3]);
        assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
        let overflow = event_with_outcome(&events, "pcm_limit");
        assert_eq!(
            overflow.sample_count,
            if initial_overflow {
                48_000
            } else {
                48_000 * 541
            }
        );
        let metadata = capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: "overflow".into(),
                session_id: session.session_id,
            })
            .unwrap();
        assert_eq!(
            metadata.duration_ms,
            if initial_overflow { 1_000 } else { 541_000 }
        );
        let lease = capture
            .lease_artifact(owner("overlay"), metadata.artifact_id.clone())
            .unwrap();
        let bundle = capture
            .read_artifact(owner("overlay"), metadata.artifact_id, lease.lease_id)
            .unwrap();
        assert_eq!(
            bundle
                .segments
                .iter()
                .map(|segment| segment.duration_ms)
                .sum::<u64>(),
            metadata.duration_ms
        );
        assert!(bundle
            .segments
            .iter()
            .any(|segment| segment.bytes.is_some()));
    }
}

#[derive(Clone, Copy, Debug)]
enum StreamEventPolicy {
    /// Capture continues; the optional nonterminal event names its outcome and error.
    Continues(Option<(&'static str, Option<CaptureErrorCode>)>),
    /// Capture ends with this code, releases the microphone and drops the stream.
    Ends(CaptureErrorCode),
}

// Keep: the owner-visible policy for each CPAL error-callback kind, shared by both phases.
const STREAM_EVENT_POLICY: [(cpal::ErrorKind, StreamEventPolicy); 7] = [
    (
        cpal::ErrorKind::Xrun,
        StreamEventPolicy::Continues(Some((
            "stream_error",
            Some(CaptureErrorCode::BufferUnderrun),
        ))),
    ),
    (
        cpal::ErrorKind::DeviceChanged,
        StreamEventPolicy::Continues(Some(("audio_route_changed", None))),
    ),
    (
        cpal::ErrorKind::RealtimeDenied,
        StreamEventPolicy::Continues(None),
    ),
    (
        cpal::ErrorKind::DeviceNotAvailable,
        StreamEventPolicy::Ends(CaptureErrorCode::DeviceUnavailable),
    ),
    (
        cpal::ErrorKind::StreamInvalidated,
        StreamEventPolicy::Ends(CaptureErrorCode::StreamInvalidated),
    ),
    (
        cpal::ErrorKind::PermissionDenied,
        StreamEventPolicy::Ends(CaptureErrorCode::MicrophonePermissionDenied),
    ),
    (
        cpal::ErrorKind::BackendError,
        StreamEventPolicy::Ends(CaptureErrorCode::StreamBackendError),
    ),
];

const NOTIFICATION_OUTCOMES: [&str; 3] = ["stream_error", "audio_route_changed", "pcm_limit"];

fn assert_nonterminal_event(
    events: &[CaptureEvent],
    note: Option<(&'static str, Option<CaptureErrorCode>)>,
    phase: CapturePhase,
    case: &str,
) {
    let observed: Vec<_> = events
        .iter()
        .filter(|event| NOTIFICATION_OUTCOMES.contains(&event.outcome))
        .map(|event| (event.outcome, event.error, event.phase))
        .collect();
    let expected: Vec<_> = note
        .into_iter()
        .map(|(outcome, error)| (outcome, error, phase))
        .collect();
    assert_eq!(observed, expected, "{case}");
}

fn assert_terminal_cleanup(
    capture: &DesktopAudioCapture,
    events: &[CaptureEvent],
    drops: &std::sync::atomic::AtomicUsize,
    code: CaptureErrorCode,
    case: &str,
) {
    // Underrun warnings share the outcome; the terminal event is the last one.
    let terminal = events
        .iter()
        .rfind(|event| event.outcome == "stream_error")
        .unwrap_or_else(|| panic!("{case}: terminal stream_error event"));
    assert_eq!(terminal.phase, CapturePhase::Idle, "{case}");
    assert_eq!(terminal.error, Some(code), "{case}");
    let snapshot = capture.snapshot().unwrap();
    assert_eq!(snapshot.phase, CapturePhase::Idle, "{case}");
    assert_eq!(snapshot.last_error, Some(code), "{case}");
    assert_eq!(
        snapshot.artifact_count, 0,
        "{case}: recording bundle discarded"
    );
    assert_eq!(drops.load(Ordering::Relaxed), 1, "{case}: stream dropped");
    capture
        .reserve(owner("next"), intent("after", CapturePurpose::PushToTalk))
        .unwrap_or_else(|error| panic!("{case}: microphone ownership released: {error:?}"));
}

// Keep: AC6, AC8-AC12 while the actor waits for actual PCM.
#[test]
fn stream_notifications_awaiting_first_pcm_follow_the_event_policy() {
    for (kind, policy) in STREAM_EVENT_POLICY {
        let case = format!("{kind:?} while awaiting PCM");
        let (backend, drops) = FakeBackend::immediate(PlayBehavior::Script(vec![
            FakeCallback::Notify(kind),
            FakeCallback::Pcm(vec![0.1; 32]),
        ]));
        let (capture, events) = spawn_with_events(backend, test_policy());
        let reservation = capture
            .reserve(
                owner("overlay"),
                intent("waiting", CapturePurpose::PushToTalk),
            )
            .unwrap();
        let result = capture.begin(reservation);
        match policy {
            StreamEventPolicy::Continues(note) => {
                let session = result.unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(session.phase, CapturePhase::Recording, "{case}");
                assert_nonterminal_event(
                    &events.lock().unwrap(),
                    note,
                    CapturePhase::WaitingForFirstCallback,
                    &case,
                );
                assert_eq!(drops.load(Ordering::Relaxed), 0, "{case}");
            }
            StreamEventPolicy::Ends(code) => {
                assert_eq!(result.unwrap_err().code, code, "{case}");
                let events = events.lock().unwrap().clone();
                assert_terminal_cleanup(&capture, &events, &drops, code, &case);
            }
        }
    }
}

// Keep: AC9 and AC14; recoverable notifications neither mark readiness nor extend the deadline.
#[test]
fn recoverable_notifications_without_pcm_time_out_at_the_original_deadline() {
    let recoverable = [
        cpal::ErrorKind::Xrun,
        cpal::ErrorKind::DeviceChanged,
        cpal::ErrorKind::RealtimeDenied,
    ];
    let script = recoverable
        .iter()
        .cycle()
        .take(12)
        .map(|kind| FakeCallback::Notify(*kind))
        .collect();
    let (backend, drops) = FakeBackend::immediate(PlayBehavior::Script(script));
    let mut policy = test_policy();
    policy.first_callback_timeout = Duration::from_millis(60);
    let capture = spawn_coordinator(backend, policy);
    let reservation = capture
        .reserve(owner("orb"), intent("no-pcm", CapturePurpose::PushToTalk))
        .unwrap();

    let started = std::time::Instant::now();
    let error = capture.begin(reservation).unwrap_err();

    assert_eq!(error.code, CaptureErrorCode::FirstCallbackTimeout);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Idle);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

// Keep: AC7-AC12 during steady capture; accepted audio survives recoverable notifications.
#[test]
fn stream_notifications_while_recording_follow_the_event_policy() {
    for (kind, policy) in STREAM_EVENT_POLICY {
        let case = format!("{kind:?} while recording");
        let (backend, input) = FakeBackend::continuous();
        let drops = backend.drops();
        let (capture, events) = spawn_with_events(backend, test_policy());
        let session = begin(&capture, owner("overlay"), "recording");
        input.feed(&capture, 0.2, 200);
        input.notify(&capture, [kind]);
        match policy {
            StreamEventPolicy::Continues(note) => {
                assert_eq!(
                    capture.snapshot().unwrap().phase,
                    CapturePhase::Recording,
                    "{case}"
                );
                assert_nonterminal_event(
                    &events.lock().unwrap(),
                    note,
                    CapturePhase::Recording,
                    &case,
                );
                input.feed(&capture, 0.2, 200);
                let artifact = capture
                    .stop(StopCapture {
                        owner: owner("overlay"),
                        intent_id: "recording".into(),
                        session_id: session.session_id,
                    })
                    .unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(artifact.duration_ms, 400, "{case}");
                assert_eq!(drops.load(Ordering::Relaxed), 1, "{case}: stopped stream");
            }
            StreamEventPolicy::Ends(_) => {
                let recorded = events.lock().unwrap().clone();
                assert_interrupted(&capture, &recorded, &drops, &session, 200);
            }
        }
    }
}

fn assert_interrupted(
    capture: &DesktopAudioCapture,
    events: &[CaptureEvent],
    drops: &std::sync::atomic::AtomicUsize,
    session: &CaptureSessionMetadata,
    duration: u64,
) {
    let request = StopCapture {
        owner: owner("overlay"),
        intent_id: session.intent_id.clone(),
        session_id: session.session_id.clone(),
    };
    let first = capture.stop(request.clone()).unwrap();
    let replay = capture.stop(request).unwrap();
    assert_eq!(first.duration_ms, duration);
    assert_eq!(first.artifact_id, replay.artifact_id);
    assert_eq!(serde_json::to_value(&replay).unwrap()["interrupted"], true);
    let sealed: Vec<_> = events
        .iter()
        .filter(|e| e.outcome == "artifact_created")
        .collect();
    assert_eq!(sealed.len(), 1);
    assert_eq!(
        serde_json::to_value(sealed[0]).unwrap()["interrupted"],
        true
    );
    assert_eq!(capture.snapshot().unwrap().artifact_count, 1);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    capture
        .reserve(owner("overlay"), intent("next", CapturePurpose::PushToTalk))
        .unwrap();
}

#[test]
fn fatal_latched_during_stop_is_replayed_and_short_interruption_has_no_offer() {
    let (backend, input) = FakeBackend::continuous();
    let callbacks = std::sync::Arc::new(input);
    let during_stop = callbacks.clone();
    let capture = DesktopAudioCapture::start_with_backend(
        backend,
        test_policy(),
        std::sync::Arc::new(move |event| {
            if event.outcome == "stop_requested" {
                during_stop.report([cpal::ErrorKind::DeviceNotAvailable]);
            }
        }),
    )
    .unwrap();
    let session = begin(&capture, owner("overlay"), "manual");
    callbacks.feed(&capture, 0.2, 600);
    let request = StopCapture {
        owner: owner("overlay"),
        session_id: session.session_id,
        intent_id: session.intent_id,
    };
    let first = capture.stop(request.clone()).unwrap();
    assert!(first.interrupted);
    assert_eq!(
        first.artifact_id,
        capture.stop(request).unwrap().artifact_id
    );

    let (backend, input) = FakeBackend::continuous();
    let (capture, events) = spawn_with_events(backend, AudioCapturePolicy::default());
    capture.freeze_time();
    begin(&capture, owner("overlay"), "brief");
    input.feed(&capture, 0.2, 60);
    input.notify(&capture, [cpal::ErrorKind::DeviceNotAvailable]);
    let terminal = event_with_outcome(&events, "stop_failed");
    assert!(terminal.interrupted);
    assert_eq!(terminal.error, Some(CaptureErrorCode::RecordingTooShort));
    assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
}

#[test]
fn stalled_callbacks_require_confirmed_loss_and_protect_the_pending_bundle() {
    for missing in [false, true] {
        let (mut backend, input) = FakeBackend::continuous();
        backend.missing = missing;
        let (capture, events) = spawn_with_events(
            backend,
            AudioCapturePolicy {
                maximum_artifact_count: 1,
                ..test_policy()
            },
        );
        capture.freeze_time();
        let session = begin(&capture, owner("overlay"), "stalled");
        for _ in 0..2 {
            input.feed(&capture, 0.2, 200);
            capture.advance_time(Duration::from_secs(1));
            assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
        }
        capture.advance_time(Duration::from_secs(1));
        if !missing {
            assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
            continue;
        }
        assert!(event_with_outcome(&events, "artifact_created").interrupted);
        let next = capture
            .reserve(owner("overlay"), intent("next", CapturePurpose::PushToTalk))
            .unwrap();
        assert_eq!(
            capture.begin(next).unwrap_err().code,
            CaptureErrorCode::ArtifactCapacityReached
        );
        let audio = capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: "stalled".into(),
                session_id: session.session_id,
            })
            .unwrap();
        assert_eq!(audio.duration_ms, 400);
        assert!(audio.interrupted);
    }
}

/// More notifications than the bounded backend event queue holds.
const WARNING_BURST: usize = 64;

fn xrun_burst() -> impl Iterator<Item = FakeCallback> {
    (0..WARNING_BURST).map(|_| FakeCallback::Notify(cpal::ErrorKind::Xrun))
}

// Keep: F1 regression; a warning burst that fills the event queue loses neither readiness
// nor the terminal error, in either capture phase.
#[test]
fn terminal_errors_and_readiness_survive_a_saturated_event_queue() {
    let pcm = || FakeCallback::Pcm(vec![0.1; 9_600]);
    let unavailable = || FakeCallback::Notify(cpal::ErrorKind::DeviceNotAvailable);
    let cases: [(&str, Vec<FakeCallback>, Option<CaptureErrorCode>, bool); 3] = [
        (
            "PCM, burst, device lost",
            std::iter::once(pcm())
                .chain(xrun_burst())
                .chain([unavailable()])
                .collect(),
            Some(CaptureErrorCode::DeviceUnavailable),
            true,
        ),
        (
            "burst, PCM",
            xrun_burst().chain([pcm()]).collect(),
            None,
            true,
        ),
        (
            "burst, PCM, device lost",
            xrun_burst().chain([pcm(), unavailable()]).collect(),
            Some(CaptureErrorCode::DeviceUnavailable),
            false,
        ),
    ];
    for (case, script, terminal, becomes_ready) in cases {
        let (backend, drops) = FakeBackend::immediate(PlayBehavior::Script(script));
        let mut policy = test_policy();
        policy.first_callback_timeout = Duration::from_millis(300);
        let (capture, events) = spawn_with_events(backend, policy);
        let reservation = capture
            .reserve(
                owner("overlay"),
                intent("burst", CapturePurpose::PushToTalk),
            )
            .unwrap();
        let result = capture.begin(reservation);
        if becomes_ready {
            let session = result.unwrap_or_else(|error| panic!("{case}: {error:?}"));
            assert_eq!(session.phase, CapturePhase::Recording, "{case}");
        } else {
            assert_eq!(result.unwrap_err().code, terminal.unwrap(), "{case}");
        }
        let snapshot = capture.snapshot().unwrap();
        match terminal {
            Some(_) if becomes_ready => {
                let recorded = events.lock().unwrap().clone();
                let terminal = recorded
                    .iter()
                    .find(|event| event.phase == CapturePhase::Idle)
                    .unwrap();
                assert!(terminal.interrupted, "{case}");
                assert_eq!(drops.load(Ordering::Relaxed), 1);
                assert_eq!(terminal.outcome, "artifact_created", "{case}");
                assert_eq!(snapshot.artifact_count, 1);
            }
            Some(code) => {
                let events = events.lock().unwrap().clone();
                assert_terminal_cleanup(&capture, &events, &drops, code, case);
            }
            None => {
                assert_eq!(snapshot.phase, CapturePhase::Recording, "{case}");
                assert_eq!(drops.load(Ordering::Relaxed), 0, "{case}");
            }
        }
    }

    let (backend, input) = FakeBackend::continuous();
    let drops = backend.drops();
    let (capture, events) = spawn_with_events(backend, test_policy());
    let session = begin(&capture, owner("overlay"), "recording");
    input.feed(&capture, 0.2, 200);
    input.notify(
        &capture,
        std::iter::repeat_n(cpal::ErrorKind::Xrun, WARNING_BURST)
            .chain([cpal::ErrorKind::DeviceNotAvailable]),
    );
    let recorded = events.lock().unwrap().clone();
    assert_interrupted(&capture, &recorded, &drops, &session, 200);
}

const REFILL_FIRST_CALLBACK_TIMEOUT: Duration = Duration::from_millis(100);

/// A capture whose event sink refills the backend event queue as fast as the actor drains it.
struct RefillingCapture {
    capture: DesktopAudioCapture,
    input: FakeInput,
    drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    refills: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

fn refilling_capture(behavior: PlayBehavior) -> RefillingCapture {
    let mut policy = test_policy();
    policy.first_callback_timeout = REFILL_FIRST_CALLBACK_TIMEOUT;
    policy.operation_timeout = Duration::from_secs(3);
    let (backend, input) = FakeBackend::continuous_with(behavior);
    let drops = backend.drops();
    let (sink, refills) = input.refilling_sink();
    let capture = DesktopAudioCapture::start_with_backend(backend, policy, sink).unwrap();
    RefillingCapture {
        capture,
        input,
        drops,
        refills,
    }
}

// Keep: F3 regression for AC14; an event queue that never empties cannot postpone the
// first-callback deadline.
#[test]
fn a_refilled_event_queue_cannot_postpone_the_first_callback_deadline() {
    let RefillingCapture { capture, drops, .. } =
        refilling_capture(PlayBehavior::Script(xrun_burst().collect()));
    let reservation = capture
        .reserve(owner("orb"), intent("overload", CapturePurpose::PushToTalk))
        .unwrap();

    let started = std::time::Instant::now();
    let result = capture.begin(reservation);
    let elapsed = started.elapsed();

    assert_eq!(
        result.unwrap_err().code,
        CaptureErrorCode::FirstCallbackTimeout
    );
    assert!(
        elapsed < REFILL_FIRST_CALLBACK_TIMEOUT + Duration::from_millis(900),
        "timed out after {elapsed:?}"
    );
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Idle);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

// Keep: F3 regression; while recording, an event queue that never empties cannot keep the
// actor from answering stop, and accepted audio survives.
#[test]
fn a_refilled_event_queue_cannot_starve_commands_while_recording() {
    let RefillingCapture {
        capture,
        input,
        drops,
        refills,
    } = refilling_capture(PlayBehavior::Samples(Vec::new()));
    let session = begin(&capture, owner("overlay"), "recording");
    input.feed(&capture, 0.2, 200);
    input.report(std::iter::repeat_n(cpal::ErrorKind::Xrun, WARNING_BURST));
    // Send stop only once the actor is draining the refilled queue, not before it starts.
    let draining = std::time::Instant::now();
    while refills.load(Ordering::Relaxed) < 2 * WARNING_BURST {
        assert!(
            draining.elapsed() < Duration::from_secs(1),
            "refill stalled"
        );
        std::thread::yield_now();
    }

    let started = std::time::Instant::now();
    let result = capture.stop(StopCapture {
        owner: owner("overlay"),
        intent_id: "recording".into(),
        session_id: session.session_id,
    });
    let elapsed = started.elapsed();

    assert_eq!(result.unwrap().duration_ms, 200);
    assert!(
        elapsed < Duration::from_secs(1),
        "stop answered after {elapsed:?}"
    );
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

// Keep: AC13; an older stream's callbacks and queued events cannot touch the current capture.
#[test]
fn stale_stream_notifications_cannot_affect_a_newer_recording() {
    let (backend, input) = FakeBackend::continuous();
    let drops = backend.drops();
    let (capture, events) = spawn_with_events(backend, test_policy());
    let first = capture
        .reserve(
            owner("overlay"),
            intent("first", CapturePurpose::PushToTalk),
        )
        .unwrap();
    let stale_generation = first.generation;
    capture.begin(first).unwrap();
    let stale = input.detach();
    capture
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "first".to_owned(),
            session_id: None,
            reason: "user_cancelled",
        })
        .unwrap();
    let session = begin(&capture, owner("overlay"), "second");
    let current = events.lock().unwrap().len();

    for kind in STREAM_EVENT_POLICY.map(|(kind, _)| kind) {
        stale.notify(&capture, [kind]);
    }
    for event in [
        crate::audio::backend::BackendEvent::StreamError(
            stale_generation,
            CaptureErrorCode::DeviceUnavailable,
        ),
        crate::audio::backend::BackendEvent::StreamError(
            stale_generation,
            CaptureErrorCode::BufferUnderrun,
        ),
        crate::audio::backend::BackendEvent::DefaultInputChanged(
            stale_generation,
            "audio_route_changed",
        ),
        crate::audio::backend::BackendEvent::PcmLimitReached(stale_generation),
    ] {
        capture.inject_backend_event(event);
    }
    input.feed(&capture, 0.2, 200);
    capture.snapshot().unwrap();

    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
    assert_nonterminal_event(
        &events.lock().unwrap()[current..],
        None,
        CapturePhase::Recording,
        "stale generation",
    );
    assert_eq!(
        drops.load(Ordering::Relaxed),
        1,
        "only the cancelled stream"
    );
    capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "second".into(),
            session_id: session.session_id,
        })
        .unwrap();
}

// Keep: CASES 1, 3, 6 — fake capture emits first nonempty PCM once, one sample-derived stop on
// automatic limit with no duplicate on repeated stop, and unpaired boundaries across cancel/restart.
#[cfg(target_os = "macos")]
#[test]
fn capture_lifecycle_emits_deduplicated_stop_and_unpaired_perf_boundaries() {
    const CHILD: &str = "ECHO_TEST_PERF_LIFECYCLE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.env(CHILD, "1").args([
            "--exact",
            "audio::tests::lifecycle::capture_lifecycle_emits_deduplicated_stop_and_unpaired_perf_boundaries",
            "--nocapture",
        ]);
        assert!(
            child.status().unwrap().success(),
            "perf lifecycle child failed"
        );
        return;
    }

    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink_lines = std::sync::Arc::clone(&lines);
    crate::services::performance::enable_global_for_test(
        1,
        Duration::from_millis(25),
        move |line| sink_lines.lock().unwrap().push(line.to_owned()),
    );

    let backend = FakeBackend::sequence([
        PlayBehavior::Script(vec![
            FakeCallback::Pcm(Vec::new()),
            FakeCallback::Pcm(vec![0.2; 7_200]),
            FakeCallback::Pcm(vec![0.2; 7_200]),
        ]),
        PlayBehavior::Samples(vec![0.2; 4_800]),
        PlayBehavior::Samples(vec![0.2; 9_600]),
    ]);
    let (capture, events) = spawn_with_events(backend, test_policy());
    capture.freeze_time();

    // 1. Automatic 10-minute deadline seals once; repeated manual stop does not duplicate stop_us.
    let capped = begin(&capture, owner("overlay"), "deadline");
    capture.advance_time(Duration::from_secs(600));
    let _ = event_with_outcome(&events, "artifact_created");
    let metadata = capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "deadline".into(),
            session_id: capped.session_id.clone(),
        })
        .unwrap();
    assert_eq!(metadata.duration_ms, 300);

    // 2. Cancelled capture leaves an unpaired pcm_us before a rapid restart completes cleanly.
    let cancelled = begin(&capture, owner("overlay"), "cancelled");
    capture
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "cancelled".into(),
            session_id: Some(cancelled.session_id),
            reason: "user_cancelled",
        })
        .unwrap();
    let restarted = begin(&capture, owner("overlay"), "restarted");
    let restarted_meta = capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "restarted".into(),
            session_id: restarted.session_id,
        })
        .unwrap();
    assert_eq!(restarted_meta.duration_ms, 200);

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let guard = lines.lock().unwrap();
        let non_sample_count = guard
            .iter()
            .filter(|line| !line.starts_with("perf sample_us="))
            .count();
        if non_sample_count >= 5
            && guard
                .last()
                .is_some_and(|line| line.starts_with("perf sample_us="))
        {
            break;
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(5));
    }

    let recorded = lines.lock().unwrap().clone();
    let perf_events: Vec<_> = recorded
        .iter()
        .filter(|line| !line.starts_with("perf sample_us="))
        .collect();
    let kinds: Vec<_> = perf_events
        .iter()
        .map(|line| line.split('=').next().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "perf pcm_us",
            "perf stop_us",
            "perf pcm_us",
            "perf pcm_us",
            "perf stop_us",
        ],
        "recorded lines: {recorded:?}"
    );
    assert!(
        recorded
            .last()
            .is_some_and(|line| line.starts_with("perf sample_us=")),
        "expected trailing sample line in {recorded:?}"
    );
    assert!(
        perf_events[1].ends_with(" recording_ms=300"),
        "expected 300ms sample duration: {}",
        perf_events[1]
    );
    assert!(
        perf_events[4].ends_with(" recording_ms=200"),
        "expected 200ms sample duration: {}",
        perf_events[4]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn capture_first_piece_cut_marks_once_per_capture_and_never_when_disabled() {
    const CHILD: &str = "ECHO_TEST_PERF_PIECE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.env(CHILD, "1").args([
            "--exact",
            "audio::tests::lifecycle::capture_first_piece_cut_marks_once_per_capture_and_never_when_disabled",
            "--nocapture",
        ]);
        assert!(child.status().unwrap().success(), "perf piece child failed");
        return;
    }

    let policy = AudioCapturePolicy {
        minimum_capture_duration: Duration::ZERO,
        minimum_sample_count: 0,
        ..Default::default()
    };
    let (backend, input) = FakeBackend::continuous();
    let (capture, events) = spawn_with_events(backend, policy);

    // Before Debug log is enabled, a real piece cut emits nothing and buffers no mark.
    let before_enable = begin(&capture, owner("overlay"), "before-enable");
    input.feed(&capture, 0.2, 2_000);
    input.feed(&capture, 0.0, 500);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.outcome == "segment_closed"
                && event.intent_id.as_deref() == Some("before-enable"))
            .count(),
        1
    );
    capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "before-enable".into(),
            session_id: before_enable.session_id,
        })
        .unwrap();

    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink_lines = std::sync::Arc::clone(&lines);
    crate::services::performance::enable_global_for_test(
        1,
        Duration::from_millis(25),
        move |line| sink_lines.lock().unwrap().push(line.to_owned()),
    );

    // Capture 1 cuts two pieces; piece_us must fire once at the first cut.
    let first = begin(&capture, owner("overlay"), "two-pieces");
    input.feed(&capture, 0.2, 2_000);
    input.feed(&capture, 0.0, 500);
    input.feed(&capture, 0.2, 2_000);
    input.feed(&capture, 0.0, 500);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.outcome == "segment_closed"
                && event.intent_id.as_deref() == Some("two-pieces"))
            .count(),
        2
    );
    capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "two-pieces".into(),
            session_id: first.session_id,
        })
        .unwrap();

    // Capture 2 cuts one piece; it gets its own single piece_us mark.
    let second = begin(&capture, owner("overlay"), "second-capture");
    input.feed(&capture, 0.2, 2_000);
    input.feed(&capture, 0.0, 500);
    capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "second-capture".into(),
            session_id: second.session_id,
        })
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let guard = lines.lock().unwrap();
        let non_sample_count = guard
            .iter()
            .filter(|line| !line.starts_with("perf sample_us="))
            .count();
        if non_sample_count >= 6
            && guard
                .last()
                .is_some_and(|line| line.starts_with("perf sample_us="))
        {
            break;
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(5));
    }

    let recorded = lines.lock().unwrap().clone();
    let perf_events: Vec<_> = recorded
        .iter()
        .filter(|line| !line.starts_with("perf sample_us="))
        .collect();
    let kinds: Vec<_> = perf_events
        .iter()
        .map(|line| line.split('=').next().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "perf pcm_us",
            "perf piece_us",
            "perf stop_us",
            "perf pcm_us",
            "perf piece_us",
            "perf stop_us",
        ],
        "recorded lines: {recorded:?}"
    );
    let parse_us = |line: &str| -> u64 {
        line.split(' ')
            .nth(1)
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
            .parse::<u64>()
            .unwrap()
    };
    for piece_line in [perf_events[1], perf_events[4]] {
        let value = piece_line
            .strip_prefix("perf piece_us=")
            .expect("piece_us line");
        assert!(
            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
            "piece_us line must contain only a timestamp: {piece_line}"
        );
    }
    assert!(parse_us(perf_events[0]) <= parse_us(perf_events[1]));
    assert!(parse_us(perf_events[1]) <= parse_us(perf_events[2]));
    assert!(parse_us(perf_events[3]) <= parse_us(perf_events[4]));
    assert!(parse_us(perf_events[4]) <= parse_us(perf_events[5]));
}

#[test]
fn recording_level_uses_unfiltered_stereo_windows_without_changing_audio_or_capture_events() {
    let run = |label: &str, metered: bool| {
        let (backend, input) = FakeBackend::continuous();
        let (send, levels) = std::sync::mpsc::channel();
        let (events, outcomes) = std::sync::mpsc::channel();
        let sink: LevelSink = Arc::new(move |level| {
            send.send(level).unwrap();
            true
        });
        let capture = DesktopAudioCapture::start_metered(
            backend.with_format(48_000, 2),
            test_policy(),
            Arc::new(move |event| {
                events
                    .send((
                        event.sequence,
                        event.outcome,
                        event.phase,
                        event.sample_count,
                    ))
                    .unwrap()
            }),
            metered.then_some(sink),
        )
        .unwrap();
        capture.freeze_time();
        let session = begin(&capture, owner(label), "live");
        let silent = vec![0.; 1920];
        input.feed_samples(&capture, &silent);
        let burst: Vec<_> = (0..960)
            .flat_map(|frame| {
                let sine = (frame as f32 * std::f32::consts::TAU / 48.).sin();
                [sine, 0.]
            })
            .collect();
        capture.advance_time(Duration::from_millis(20));
        input.feed_samples(&capture, &burst[..301]);
        input.feed_samples(&capture, &burst[301..]);
        input.feed_samples(&capture, &silent);
        capture.advance_time(Duration::from_millis(20));
        for _ in 0..30 {
            input.feed_samples(&capture, &silent);
            capture.advance_time(Duration::from_millis(20));
        }
        input.feed_samples(&capture, &[f32::NAN; 1920]);
        input.feed_samples(&capture, &[f32::INFINITY; 1920]);
        input.feed_samples(&capture, &[2.; 1920]);
        capture.advance_time(Duration::from_millis(40));
        // Step to -33 dBFS RMS, halfway up the meter.
        let mid: Vec<_> = burst
            .iter()
            .map(|v| v * 2. * 10_f32.powf(-33. / 20.))
            .collect();
        for _ in 0..16 {
            input.feed_samples(&capture, &mid);
            capture.advance_time(Duration::from_millis(20));
        }
        // The segmenter needs 120 ms of speech above the recent clip's
        // relative quiet threshold before it will seal an artifact.
        for _ in 0..10 {
            input.feed_samples(&capture, &burst);
            capture.advance_time(Duration::from_millis(20));
        }
        let artifact = capture
            .stop(StopCapture {
                owner: owner(label),
                intent_id: "live".into(),
                session_id: session.session_id.clone(),
            })
            .unwrap();
        let lease = capture
            .lease_artifact(owner(label), artifact.artifact_id.clone())
            .unwrap();
        let audio = capture
            .read_artifact(owner(label), artifact.artifact_id, lease.lease_id)
            .unwrap();
        let readings: Vec<_> = levels.try_iter().collect();
        if metered && label == "overlay" {
            assert_eq!(readings.len(), 31);
            for (index, event) in readings.iter().enumerate() {
                assert_eq!(event.sequence, index as u64 + 1);
                assert_eq!(event.intent_id, "live");
                assert_eq!(event.session_id, session.session_id);
                assert!((0.0..=1.0).contains(&event.level));
            }
            assert_eq!(readings[0].level, 0.);
            assert!((readings[1].level - 0.55067).abs() < 0.001);
            assert!((readings[2].level - 0.55067 * (-40_f64 / 140.).exp()).abs() < 0.001);
            assert!(readings[16].level < 0.01);
            assert!((0.55..0.56).contains(&readings[17].level));
            assert!((0.50..0.51).contains(&readings[25].level));
            assert!(readings[30].level > 0.999);
            let wire = serde_json::to_value(&readings[1]).unwrap();
            assert_eq!(wire.as_object().unwrap().len(), 5);
            assert!(wire["measuredAtMs"].as_u64().unwrap() > 0);
        } else {
            assert!(readings.is_empty());
        }
        (
            audio.segments[0].bytes.clone().unwrap(),
            outcomes.try_iter().collect::<Vec<_>>(),
        )
    };
    let plain = run("overlay", false);
    assert_eq!(plain, run("overlay", true));
    assert_eq!(plain, run("dashboard", true));
}

fn selected_capture(
    capture: &DesktopAudioCapture,
    id: &str,
) -> Result<CaptureSessionMetadata, CaptureError> {
    let mut reservation = capture
        .reserve(owner("overlay"), intent(id, CapturePurpose::PushToTalk))
        .unwrap();
    reservation.microphone_input = Some("a".repeat(64));
    capture.begin(reservation)
}

#[test]
fn microphone_input_falls_back_once_then_returns_to_the_saved_device() {
    let selected = "a".repeat(64);
    let mut backend = FakeBackend::sequence([
        PlayBehavior::Samples(vec![0.1; 32]),
        PlayBehavior::FailedPlay(CaptureErrorCode::DeviceUnavailable, vec![]),
        PlayBehavior::Samples(vec![0.1; 32]),
        PlayBehavior::Samples(vec![0.1; 32]),
    ]);
    backend.resolutions.extend([
        Ok(None),
        Ok(Some(selected.clone())),
        Ok(None),
        Ok(Some(selected.clone())),
    ]);
    let opened = backend.opened.clone();
    let drops = backend.drops();
    let (capture, events) = spawn_with_events(backend, test_policy());
    for (intent_id, fallback, dropped) in [
        ("missing", true, 0),
        ("removed", true, 2),
        ("back", false, 3),
    ] {
        let mut reservation = capture
            .reserve(
                owner("overlay"),
                intent(intent_id, CapturePurpose::PushToTalk),
            )
            .unwrap();
        reservation.microphone_input = Some(selected.clone());
        let generation = reservation.generation;
        let session = capture.begin(reservation).unwrap();
        assert_eq!(session.microphone_fallback, fallback);
        assert_eq!(drops.load(Ordering::Relaxed), dropped);
        let event = event_with_outcome(&events, "first_callback");
        assert_eq!(
            event.session_id.as_deref(),
            Some(session.session_id.as_str())
        );
        assert_eq!(event.microphone_fallback, fallback);
        assert!(!serde_json::to_string(&event).unwrap().contains(&selected));
        capture.inject_backend_event(crate::audio::backend::BackendEvent::StreamError(
            generation,
            CaptureErrorCode::BufferUnderrun,
        ));
        assert_eq!(capture.snapshot().unwrap().sample_count, 32);
        capture.snapshot().unwrap();
        assert_eq!(
            event_with_outcome(&events, "stream_error").session_id,
            event.session_id
        );
        capture
            .cancel(CancelCapture {
                owner: owner("overlay"),
                intent_id: intent_id.into(),
                session_id: Some(session.session_id),
                reason: "user_cancelled",
            })
            .unwrap();
    }
    assert_eq!(
        *opened.lock().unwrap(),
        [None, Some(selected.clone()), None, Some(selected)]
    );
}

#[test]
fn microphone_input_refuses_failed_scans_unconfirmed_loss_denial_and_any_accepted_pcm() {
    use CaptureErrorCode::*;
    let present = Ok(Some("a".repeat(64)));
    let failed = Err(CaptureError::new(
        MicrophoneUnavailable,
        "microphone_inventory",
    ));
    for (resolutions, code, samples, opens) in [
        (vec![failed.clone()], MicrophoneUnavailable, vec![], 0),
        (vec![present.clone(), failed], DeviceUnavailable, vec![], 1),
        (
            vec![present.clone(), present.clone()],
            DeviceUnavailable,
            vec![],
            1,
        ),
        (vec![present.clone()], MicrophonePermissionDenied, vec![], 1),
        (vec![present.clone()], StreamPlayFailed, vec![], 1),
        (vec![present], StreamInvalidated, vec![0.1; 32], 1),
        (vec![Ok(None)], DeviceUnavailable, vec![], 1),
    ] {
        let (mut backend, _) = FakeBackend::immediate(PlayBehavior::FailedPlay(code, samples));
        backend.resolutions.extend(resolutions);
        let opened = backend.opened.clone();
        let capture = spawn_coordinator(backend, test_policy());
        assert_eq!(
            selected_capture(&capture, "failure").unwrap_err().code,
            code
        );
        assert_eq!(opened.lock().unwrap().len(), opens);
        assert!(!capture.has_reservation());
        assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    }
}

#[test]
fn microphone_input_rejects_invalid_config_and_cancellation_during_fallback() {
    for (rate, channels) in [(0, 1), (48_000, 0)] {
        let (backend, _) = FakeBackend::immediate(PlayBehavior::NoCallback);
        let mut backend = backend.with_format(rate, channels);
        backend.resolutions.push_back(Ok(Some("a".repeat(64))));
        let capture = spawn_coordinator(backend, test_policy());
        assert_eq!(
            selected_capture(&capture, "invalid").unwrap_err().code,
            CaptureErrorCode::DeviceConfigFailed
        );
        assert!(!capture.has_reservation());
    }

    let (mut backend, started, release, drops) = FakeBackend::blocked();
    backend.resolutions.push_back(Ok(None));
    let (capture, events) = spawn_with_events(backend, test_policy());
    let worker = capture.clone();
    let pending = std::thread::spawn(move || selected_capture(&worker, "cancel"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    capture
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "cancel".into(),
            session_id: None,
            reason: "hotkey_released",
        })
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        pending.join().unwrap().unwrap_err().code,
        CaptureErrorCode::CaptureCancelled
    );
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    assert!(!capture.has_reservation());
    assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .all(|event| !event.microphone_fallback));
}

fn sound_reservation(capture: &DesktopAudioCapture, id: &str) -> CaptureReservation {
    let mut reservation = capture
        .reserve(owner("overlay"), intent(id, CapturePurpose::PushToTalk))
        .unwrap();
    reservation.sound_volume = 35;
    reservation
}

#[test]
fn recording_sounds_use_accepted_pcm_and_closed_stream_once_without_changing_speech() {
    use std::sync::{mpsc, Arc};
    let samples = vec![0.2; 14_400];
    for (automatic, fallback) in [(false, false), (true, false), (false, true)] {
        let mut backend = FakeBackend::sequence([PlayBehavior::Samples(samples.clone())]);
        backend.endpoint = Some(cpal::DeviceId::new(cpal::ALL_HOSTS[0], "fixture"));
        backend
            .resolutions
            .push_back(Ok((!fallback).then(|| "selected".into())));
        let drops = backend.drops();
        let capture = spawn_coordinator(backend, test_policy());
        capture.freeze_time();
        let (tx, rx) = mpsc::channel();
        assert!(capture
            .inner
            .gate
            .sounds
            .output
            .set(Arc::new(move |cue| {
                tx.send((cue.start(), drops.load(Ordering::Relaxed), cue))
                    .unwrap();
            }))
            .is_ok());
        let mut reservation = sound_reservation(&capture, "speech");
        reservation.microphone_input = Some("selected".into());
        let session = capture.begin(reservation).unwrap();
        assert_eq!(session.microphone_fallback, fallback);
        let opening = if cfg!(windows) && fallback {
            assert!(!capture.inner.gate.sounds.started());
            None
        } else {
            let (start, drops, cue) = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(start);
            assert_eq!(drops, 0);
            assert_eq!(cue.input.as_ref().unwrap().id(), "fixture");
            Some(cue)
        };
        if automatic {
            capture.advance_time(Duration::from_secs(600));
        }
        let request = StopCapture {
            owner: owner("overlay"),
            intent_id: session.intent_id,
            session_id: session.session_id,
        };
        let metadata = capture.stop(request.clone()).unwrap();
        assert!(capture
            .inner
            .gate
            .sounds
            .stop_requested
            .load(Ordering::Relaxed));
        assert!(opening.is_none_or(|cue| !cue.valid()));
        let (start, drops, completion) = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!start);
        assert_eq!(drops, 1);
        assert_eq!(
            capture.stop(request).unwrap().artifact_id,
            metadata.artifact_id
        );
        let lease = capture
            .lease_artifact(owner("overlay"), metadata.artifact_id.clone())
            .unwrap();
        let audio = capture
            .read_artifact(owner("overlay"), metadata.artifact_id, lease.lease_id)
            .unwrap();
        assert_eq!(&*audio.whole_wav(), encode_wav(&samples, 48000, 1));
        let _muted = capture
            .reserve(
                owner("overlay"),
                intent("restart", CapturePurpose::PushToTalk),
            )
            .unwrap();
        assert!(!completion.valid());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn recording_sounds_complete_silence_and_short_recordings_but_skip_empty_start() {
    for short in [false, true] {
        let mut policy = test_policy();
        policy.minimum_sample_count = 10;
        policy.minimum_signal_rms = 0.003;
        policy.minimum_signal_peak = 0.02;
        let mut backend =
            FakeBackend::sequence([PlayBehavior::Samples(vec![
                0.;
                if short { 0 } else { 14400 }
            ])]);
        if short {
            backend.endpoint = Some(cpal::DeviceId::new(cpal::ALL_HOSTS[0], "empty"));
        }
        let capture = spawn_coordinator(backend, policy);
        let sounds = observe_sounds(&capture);
        let session = capture.begin(sound_reservation(&capture, "quiet")).unwrap();
        if short {
            assert!(!capture.inner.gate.sounds.started());
        }
        let error = capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: session.intent_id,
                session_id: session.session_id,
            })
            .unwrap_err();
        assert_eq!(
            error.code,
            if short {
                CaptureErrorCode::RecordingTooShort
            } else {
                CaptureErrorCode::LowSignal
            }
        );
        assert_eq!(
            sounds.recv_timeout(Duration::from_secs(1)).unwrap(),
            (false, 35)
        );
    }
}

#[test]
fn recording_sounds_stay_idle_on_mute_interruption_and_failed_play() {
    let mut backend = FakeBackend::sequence([
        PlayBehavior::FailedPlay(CaptureErrorCode::StreamPlayFailed, vec![0.2; 14400]),
        PlayBehavior::Samples(vec![0.2; 14400]),
        PlayBehavior::Script(vec![
            FakeCallback::Pcm(vec![0.2; 14400]),
            FakeCallback::Notify(cpal::ErrorKind::DeviceNotAvailable),
        ]),
    ]);
    backend.endpoint = Some(cpal::DeviceId::new(cpal::ALL_HOSTS[0], "fixture"));
    let capture = spawn_coordinator(backend, test_policy());
    assert!(capture
        .begin(sound_reservation(&capture, "failed"))
        .is_err());
    let muted = begin(&capture, owner("overlay"), "muted");
    capture
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: muted.intent_id,
            session_id: muted.session_id,
        })
        .unwrap();
    let interrupted = capture
        .begin(sound_reservation(&capture, "interrupted"))
        .unwrap();
    assert!(
        capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: interrupted.intent_id,
                session_id: interrupted.session_id
            })
            .unwrap()
            .interrupted
    );
    assert!(!capture.inner.gate.sounds.started());
}

fn recording_with_start() -> (
    DesktopAudioCapture,
    FakeInput,
    CaptureSessionMetadata,
    sounds::Cue,
) {
    use std::sync::{mpsc, Arc};
    let (mut backend, input) =
        FakeBackend::continuous_with(PlayBehavior::Samples(vec![0.2; 14400]));
    backend.endpoint = Some(cpal::DeviceId::new(cpal::ALL_HOSTS[0], "fixture"));
    backend.resolutions.push_back(Ok(Some("selected".into())));
    let capture = spawn_coordinator(backend, test_policy());
    let (tx, rx) = mpsc::channel();
    assert!(capture
        .inner
        .gate
        .sounds
        .output
        .set(Arc::new(move |cue| {
            let _ = tx.send(cue);
        }))
        .is_ok());
    let mut reservation = sound_reservation(&capture, "speech");
    reservation.microphone_input = Some("selected".into());
    let session = capture.begin(reservation).unwrap();
    assert!(!session.microphone_fallback);
    let cue = rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(cue.start());
    assert_eq!(cue.input.as_ref().unwrap().id(), "fixture");
    assert!(cue.permit_current());
    (capture, input, session, cue)
}

#[test]
fn recording_sound_recopy_revokes_the_submitted_start_without_requesting_stop() {
    let (capture, _input, session, cue) = recording_with_start();
    capture
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: session.intent_id,
            session_id: Some(session.session_id),
            reason: "recopy",
        })
        .unwrap();
    assert!(!cue.permit_current());
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Idle);
    assert!(!capture
        .inner
        .gate
        .sounds
        .stop_requested
        .load(Ordering::Relaxed));
}

#[test]
fn recording_sound_device_changed_revokes_the_submitted_start_during_capture() {
    let (capture, input, _session, cue) = recording_with_start();
    input.report([cpal::ErrorKind::DeviceChanged]);
    assert!(!cue.permit_current());
    assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
}

#[test]
fn recording_sound_cancellation_wins_before_and_after_release() {
    for before in [false, true] {
        let gate = CaptureGate::default();
        let reservation = gate
            .reserve(
                owner("overlay"),
                intent("end", CapturePurpose::PushToTalk),
                None,
            )
            .unwrap();
        gate.attach_session(&reservation, "id").unwrap();
        gate.set_phase(reservation.generation, CapturePhase::Stopping);
        let cancel = || {
            gate.cancel(&CancelCapture {
                owner: owner("overlay"),
                intent_id: "end".into(),
                session_id: Some("id".into()),
                reason: "cancel",
            })
            .unwrap()
        };
        if before {
            assert!(cancel());
        }
        assert_eq!(gate.release_current(reservation.generation, true), !before);
        if !before {
            assert!(!cancel());
        }
        gate.sounds.submit(reservation.generation, 50, None);
        assert!(!gate.sounds.started());
    }
}

/// Runs `test` on a stopped clock, as an app does that prepares the drafts of a recording.
fn with_clock<T>(test: impl FnOnce() -> T) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async { test() })
}

/// The settings of a recording in pieces, corrected by `ready`.
fn corrected_by(ready: Option<Arc<Ready>>) -> FrozenJobSettings {
    FrozenJobSettings {
        correction: ready.map(Correction::fixture),
        ..route(false, false)
    }
}

/// A recording whose drafts were prepared with it.
struct Drafted {
    route: Arc<FrozenJobSettings>,
    replacements: Arc<Matcher>,
    drafts: Arc<RegularDrafts>,
}

impl Drafted {
    fn reserve(
        capture: &DesktopAudioCapture,
        hosted: &HostedFixture,
        id: &str,
    ) -> (Self, CaptureReservation) {
        let mut reservation = capture
            .reserve(owner("overlay"), intent(id, CapturePurpose::PushToTalk))
            .unwrap();
        let route = Arc::new(corrected_by(hosted.polish.ready()));
        reservation.route = Some(route.clone());
        let drafts = capture
            .prepare_drafts(&reservation, AcceptDraft::Preview)
            .expect("this recording may have drafts");
        reservation.drafts = Some(drafts.clone());
        let replacements = reservation.replacements.clone();
        let drafted = Self {
            route,
            replacements,
            drafts,
        };
        (drafted, reservation)
    }

    /// The moment of the gesture. `None` while it is still to come.
    fn confirmed(&self) -> Option<Option<tokio::time::Instant>> {
        self.drafts.confirmed().now_or_never()
    }
}

// Keep: only a key press that the overlay records in pieces, under a permission for drafts that still
// holds, asks for a confirmation. Every other recording runs as if there were no drafts.
#[test]
fn only_an_overlay_recording_in_pieces_with_a_permission_for_drafts_gets_them() {
    for case in [
        "eligible",
        "revoked before the start",
        "revoked before the reply",
        "orb",
        "live route",
        "live input",
        "off",
        "final only",
        "local",
        "no route",
        "canceled",
    ] {
        with_clock(|| {
            let hosted = match case {
                "final only" => HostedFixture::gpt(),
                _ => HostedFixture::live(HostedModel::Gpt),
            };
            let (backend, _) = FakeBackend::continuous();
            let capture = spawn_coordinator(backend, test_policy());
            let window = if case == "orb" { "orb" } else { "overlay" };
            let mut reservation = capture
                .reserve(owner(window), intent("one", CapturePurpose::PushToTalk))
                .unwrap();
            let ready = match case {
                "off" => None,
                "local" => Some(Ready::s1_fixture(|_| panic!("nothing is corrected"))),
                _ => hosted.polish.ready(),
            };
            let mut route = corrected_by(ready);
            route.live = case == "live route";
            reservation.route = (case != "no route").then(|| Arc::new(route));
            match case {
                "live input" => {
                    let (queue, ingress) = queue(crate::providers::live::Tail::Padded);
                    let runtime = tokio::runtime::Handle::current();
                    let input = LiveInput::new(queue.control(), ingress, runtime);
                    reservation.live = Some(input);
                }
                "revoked before the start" => hosted.off(),
                "canceled" => capture.cancel_start(&reservation, "test"),
                _ => {}
            }
            let drafts = capture.prepare_drafts(&reservation, AcceptDraft::Preview);
            let is_prepared = matches!(case, "eligible" | "revoked before the reply");
            assert_eq!(drafts.is_some(), is_prepared, "{case}");
            if matches!(case, "live input" | "canceled") {
                return;
            }
            if case == "revoked before the reply" {
                hosted.off();
            }
            reservation.drafts = drafts.clone();
            let begun = capture.begin(reservation).unwrap();
            let is_asked = case == "eligible";
            if let Some(drafts) = drafts {
                // Nobody is asked for a gesture then, so nobody may wait for one.
                let expected = (!is_asked).then_some(None);
                assert_eq!(drafts.confirmed().now_or_never(), expected, "{case}");
                assert_eq!(drafts.is_open(), is_asked, "{case}");
                // Otherwise every piece would lock the gate to ask for them.
                let is_offered = capture.inner.gate.unbound_drafts().is_some();
                assert_eq!(is_offered, is_asked, "{case}");
            }
            assert_eq!(begun.live_confirmation_required, is_asked, "{case}");
            let confirmed = capture.confirm_drafts("one", &begun.session_id);
            assert_eq!(confirmed.is_ok(), is_asked, "{case}");
        });
    }
}

// Keep: the five seconds run from the one gesture of the recording that runs. No other name, no
// repeated call and no later recording can set or move them.
#[test]
fn one_gesture_confirms_the_drafts_of_the_recording_that_runs() {
    let hosted = HostedFixture::live(HostedModel::Gpt);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (backend, input) = FakeBackend::continuous();
        let capture = spawn_coordinator(backend, test_policy());
        let (first, reservation) = Drafted::reserve(&capture, &hosted, "one");
        assert!(
            capture.confirm_drafts("one", "").is_err(),
            "nothing runs yet"
        );
        let one = capture.begin(reservation).unwrap().session_id;
        for (intent, session) in [("one", "another"), ("another", &one), ("one", "")] {
            assert!(capture.confirm_drafts(intent, session).is_err());
        }
        assert_eq!(first.confirmed(), None);
        tokio::time::advance(Duration::from_millis(700)).await;
        let at = tokio::time::Instant::now();
        let waiting = first.drafts.confirmed();
        tokio::pin!(waiting);
        assert_eq!(waiting.as_mut().now_or_never(), None);
        let wake = capture.confirm_drafts("one", &one).unwrap();
        tokio::time::advance(Duration::from_millis(700)).await;
        drop(wake);
        assert_eq!(waiting.await, Some(at));
        assert!(
            capture.confirm_drafts("one", &one).is_err(),
            "confirmed twice"
        );
        assert_eq!(first.confirmed(), Some(Some(at)));

        input.feed(&capture, 0.3, 400);
        let stop = StopCapture {
            owner: owner("overlay"),
            intent_id: "one".into(),
            session_id: one.clone(),
        };
        capture.stop(stop).unwrap();
        let (second, reservation) = Drafted::reserve(&capture, &hosted, "one");
        let two = capture.begin(reservation).unwrap().session_id;
        assert!(capture.confirm_drafts("one", &one).is_err(), "a stale call");
        assert_eq!((first.confirmed(), second.confirmed()), (Some(None), None));
        assert!(!(first.drafts.newest())() && (second.drafts.newest())());
        assert!(!(first.drafts.hears())() && (second.drafts.hears())());
        // Without its permission the gesture still counts, but there are no drafts.
        hosted.off();
        drop(capture.confirm_drafts("one", &two).unwrap());
        assert_eq!(second.confirmed(), Some(None));
        assert!(!second.drafts.is_open());
        assert!(capture.inner.gate.unbound_drafts().is_none());
        assert_eq!(capture.snapshot().unwrap().phase, CapturePhase::Recording);
    });
}

// Keep: only the dictation that leased this very artifact with the settings and Replacements of its
// start gets the drafts, and a second one never does.
#[test]
fn only_the_dictation_of_the_recording_gets_its_drafts() {
    with_clock(|| {
        let hosted = HostedFixture::live(HostedModel::Gpt);
        let (backend, input) = FakeBackend::continuous();
        let (capture, events) = spawn_with_events(backend, test_policy());
        let (own, reservation) = Drafted::reserve(&capture, &hosted, "one");
        let session_id = capture.begin(reservation).unwrap().session_id;
        input.feed(&capture, 0.2, 2_000);
        input.feed(&capture, 0.0, 500);
        let artifact_id = event_with_outcome(&events, "segment_closed").artifact_id;
        let request = JobRequest {
            owner: "overlay".into(),
            artifact_id: artifact_id.expect("the recording has an artifact"),
            session_id,
            intent_id: "one".into(),
            artifact_intent_id: "one".into(),
            created_at: "2026-11-01T00:00:00Z".into(),
        };
        let foreign: [fn(&mut JobRequest); 5] = [
            |request| request.owner = "orb".into(),
            |request| request.artifact_id = "another".into(),
            |request| request.session_id = "another".into(),
            |request| request.intent_id = "another".into(),
            |request| request.artifact_intent_id = "another".into(),
        ];
        let binds = |request: &JobRequest, route: &_, rules: &_| {
            capture.bind_drafts(request, route, rules).is_some()
        };
        for (index, change) in foreign.into_iter().enumerate() {
            let mut request = request.clone();
            change(&mut request);
            assert!(!binds(&request, &own.route, &own.replacements), "{index}");
        }
        let same_route = Arc::new((*own.route).clone());
        assert!(!binds(&request, &same_route, &own.replacements));
        assert!(!binds(&request, &own.route, &Arc::default()));
        assert!(binds(&request, &own.route, &own.replacements));
        assert!(
            !binds(&request, &own.route, &own.replacements),
            "bound twice"
        );
    });
}

// Keep: whatever ends the recording ends its drafts first, while the stream may still take its time
// to close. Whoever waits for the gesture then stops waiting, and no gesture opens them again. When
// the permission has ended the drafts before that and nobody has them any more, only the end of the
// recording ends what is heard.
#[test]
fn every_end_of_a_recording_ends_its_drafts_before_the_stream_closes() {
    for case in [
        "stop",
        "automatic stop",
        "cancellation",
        "repeat gesture",
        "interruption",
        "overlay closed",
        "quit",
    ] {
        for stage in ["starting", "confirmed", "without drafts"] {
            with_clock(|| {
                let hosted = HostedFixture::live(HostedModel::Gpt);
                let (mut backend, input) = FakeBackend::continuous();
                let (closing, close) = backend.block_drop();
                let capture = spawn_coordinator(backend, test_policy());
                capture.freeze_time();
                let (own, reservation) = Drafted::reserve(&capture, &hosted, "one");
                let session = capture.begin(reservation).unwrap().session_id;
                let hears = own.drafts.hears();
                if stage == "without drafts" {
                    hosted.off();
                }
                if stage != "starting" {
                    drop(capture.confirm_drafts("one", &session).unwrap());
                }
                input.feed(&capture, 0.3, 400);
                assert!(hears(), "{case}, {stage}");
                let own = (stage != "without drafts").then_some(own);
                if let Some(own) = &own {
                    assert!(own.drafts.is_open());
                    assert_eq!(own.drafts.ended().now_or_never(), None);
                }
                let cancel = |reason| CancelCapture {
                    owner: owner("overlay"),
                    intent_id: "one".into(),
                    session_id: Some(session.clone()),
                    reason,
                };
                let end = || match case {
                    "stop" => {
                        let stop = StopCapture {
                            owner: owner("overlay"),
                            intent_id: "one".into(),
                            session_id: session.clone(),
                        };
                        capture.stop(stop).map(drop)
                    }
                    "automatic stop" => {
                        capture.advance_time(Duration::from_secs(600));
                        Ok(())
                    }
                    "cancellation" => capture.cancel(cancel("user_cancelled")),
                    "repeat gesture" => capture.cancel_recopy(cancel("recopy_gesture"), || {}),
                    "interruption" => {
                        input.report([cpal::ErrorKind::DeviceNotAvailable]);
                        capture.snapshot().map(drop)
                    }
                    "overlay closed" => capture.cleanup_owner(owner("overlay")),
                    _ => {
                        capture.shutdown();
                        Ok(())
                    }
                };
                std::thread::scope(|scope| {
                    let ending = scope.spawn(end);
                    closing.recv().unwrap();
                    let is_heard = hears();
                    let drafts = own.as_ref().map(|own| {
                        let ended = own.drafts.ended().now_or_never();
                        (own.drafts.is_open(), ended, own.confirmed())
                    });
                    let again = capture.confirm_drafts("one", &session).is_ok();
                    close.send(()).unwrap();
                    assert!(!is_heard && !again, "{case}, {stage}: it goes on");
                    if let Some(drafts) = drafts {
                        assert_eq!(drafts, (false, Some(()), Some(None)), "{case}, {stage}");
                    }
                    ending.join().unwrap().unwrap();
                });
            });
        }
    }

    with_clock(|| {
        let hosted = HostedFixture::live(HostedModel::Gpt);
        let backend = FakeBackend::failing(CaptureErrorCode::DeviceUnavailable);
        let capture = spawn_coordinator(backend, test_policy());
        let (own, reservation) = Drafted::reserve(&capture, &hosted, "one");
        capture.begin(reservation).unwrap_err();
        let hears = own.drafts.hears();
        assert!(!own.drafts.is_open() && !hears(), "it never recorded");
    });
}
