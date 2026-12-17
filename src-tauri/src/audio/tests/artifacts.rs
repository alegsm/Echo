use super::fixtures::*;
use crate::audio::artifacts::{ArtifactRelease, ArtifactStore, BundleIdentity};
use crate::audio::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn speech_capture() -> PlayBehavior {
    PlayBehavior::Samples(vec![0.2; 48_000 * 300 / 1_000])
}

#[test]
fn capture_artifact_is_16khz_mono_while_session_keeps_device_format() {
    install_device_config_logger();
    for channels in [1, 2] {
        check_normalized_capture(channels);
    }
}

struct DeviceChannels {
    backend: FakeBackend,
    channels: u16,
}

impl crate::audio::backend::CaptureBackend for DeviceChannels {
    type Stream = super::fixtures::FakeStream;

    fn open(
        &mut self,
        buffer: crate::audio::backend::CaptureBuffer,
    ) -> Result<crate::audio::backend::OpenedCapture<Self::Stream>, CaptureError> {
        let mut opened = self.backend.open(buffer)?;
        opened.channel_count = self.channels;
        Ok(opened)
    }

    fn play(&mut self, stream: &Self::Stream) -> Result<(), CaptureError> {
        self.backend.play(stream)
    }
}

fn check_normalized_capture(channels: u16) {
    let mut samples = vec![0.25; 480_000 * usize::from(channels)];
    // From 3 s, a complete 250 ms quiet window closes the first piece at 4.75 s.
    samples[216_000 * usize::from(channels)..240_000 * usize::from(channels)].fill(0.0);
    let (backend, _) = FakeBackend::immediate(PlayBehavior::Samples(samples));
    let policy = AudioCapturePolicy {
        pcm_headroom: PcmHeadroom::Bytes(4 * 1024 * 1024),
        ..test_policy()
    };
    let coordinator = DesktopAudioCapture::start_with_backend(
        DeviceChannels { backend, channels },
        policy,
        std::sync::Arc::new(|_| {}),
    )
    .unwrap();
    coordinator.apply_diagnostics_setting(1, true).unwrap();
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "normalized");
    assert_eq!(session.sample_rate, 48_000);
    assert_eq!(session.channel_count, channels);
    let config = device_config(&session.session_id);
    assert_eq!(config["fields"]["sampleRate"], 48_000);
    assert_eq!(config["fields"]["channelCount"], channels);
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "normalized".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();
    assert_eq!(artifact.sample_rate, 16_000);
    assert_eq!(artifact.channel_count, 1);
    // The quiet boundary and release produce two WAVs, each with a 44-byte header.
    assert_eq!(artifact.byte_size, 320_088);
    let lease = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();
    let audio = coordinator
        .read_artifact(capture_owner, artifact.artifact_id, lease.lease_id)
        .unwrap();
    assert_eq!(audio.whole_wav().len(), 320_044);
    assert_eq!(
        u32::from_le_bytes(audio.whole_wav()[24..28].try_into().unwrap()),
        16_000
    );
    assert_eq!(
        u16::from_le_bytes(audio.whole_wav()[22..24].try_into().unwrap()),
        1
    );
}

#[test]
fn stop_creates_opaque_artifact_with_shared_leases() {
    let (backend, _) = FakeBackend::immediate(speech_capture());
    let coordinator = spawn_coordinator(backend, test_policy());
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "dictation");
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "dictation".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();
    let first = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();
    let second = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();

    let audio = coordinator
        .read_artifact(
            capture_owner.clone(),
            artifact.artifact_id.clone(),
            first.lease_id.clone(),
        )
        .unwrap();
    assert_eq!(&audio.whole_wav()[..4], b"RIFF");
    coordinator
        .release_artifact(ArtifactReleaseRequest {
            owner: capture_owner.clone(),
            artifact_id: artifact.artifact_id.clone(),
            lease_id: first.lease_id,
            disposition: ArtifactReleaseDisposition::Discard,
        })
        .unwrap();
    coordinator
        .read_artifact(
            capture_owner.clone(),
            artifact.artifact_id.clone(),
            second.lease_id.clone(),
        )
        .unwrap();
    assert_eq!(
        coordinator
            .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
            .unwrap_err()
            .code,
        CaptureErrorCode::ArtifactExpired
    );
    coordinator
        .release_artifact(ArtifactReleaseRequest {
            owner: capture_owner,
            artifact_id: artifact.artifact_id,
            lease_id: second.lease_id,
            disposition: ArtifactReleaseDisposition::Discard,
        })
        .unwrap();
}

#[test]
fn artifact_expiry_and_owner_exit_cleanup_need_no_later_capture() {
    let (backend, _) = FakeBackend::immediate(speech_capture());
    let mut policy = test_policy();
    policy.artifact_ttl = Duration::from_millis(25);
    let coordinator = spawn_coordinator(backend, policy);
    coordinator.freeze_time();
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "expiring");
    coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "expiring".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();
    coordinator.advance_time(Duration::from_millis(60));
    assert_eq!(coordinator.snapshot().unwrap().artifact_count, 0);

    coordinator.cleanup_owner(capture_owner).unwrap();
    assert_eq!(coordinator.snapshot().unwrap().phase, CapturePhase::Idle);
}

#[test]
fn expired_lease_cannot_be_revived_on_release() {
    let (backend, _) = FakeBackend::immediate(speech_capture());
    let mut policy = test_policy();
    policy.lease_ttl = Duration::from_millis(15);
    let coordinator = spawn_coordinator(backend, policy);
    coordinator.freeze_time();
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "lease-expiry");
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "lease-expiry".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();
    let lease = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();
    coordinator.advance_time(Duration::from_millis(30));

    assert_eq!(
        coordinator
            .release_artifact(ArtifactReleaseRequest {
                owner: capture_owner,
                artifact_id: artifact.artifact_id,
                lease_id: lease.lease_id,
                disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
            })
            .unwrap_err()
            .code,
        CaptureErrorCode::ArtifactExpired
    );
}

#[test]
fn events_publish_the_current_post_transition_snapshot() {
    let backend = FakeBackend::sequence([speech_capture(), speech_capture()]);
    let mut policy = test_policy();
    policy.artifact_ttl = Duration::from_millis(20);
    let (coordinator, events) = spawn_with_events(backend, policy);
    coordinator.freeze_time();
    let capture_owner = owner("overlay");
    let first = begin(&coordinator, capture_owner.clone(), "first-event");
    coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "first-event".to_owned(),
            session_id: first.session_id,
        })
        .unwrap();
    let artifact_event = event_with_outcome(&events, "artifact_created");
    assert_eq!(artifact_event.phase, CapturePhase::Idle);
    assert_eq!(artifact_event.artifact_count, 1);
    assert_eq!(artifact_event.intent_id.as_deref(), Some("first-event"));

    let second_owner = owner("overlay");
    let second = begin(&coordinator, second_owner.clone(), "second-event");
    coordinator.advance_time(Duration::from_millis(50));
    let expiry_event = event_with_outcome(&events, "artifact_expired");
    assert_eq!(expiry_event.phase, CapturePhase::Recording);
    assert_eq!(expiry_event.intent_id.as_deref(), Some("second-event"));
    assert_eq!(expiry_event.artifact_count, 1);

    coordinator
        .cancel(CancelCapture {
            owner: second_owner,
            intent_id: "second-event".to_owned(),
            session_id: Some(second.session_id),
            reason: "user_cancelled",
        })
        .unwrap();
    coordinator.advance_time(Duration::from_millis(20));
    let cancel_event = events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(cancel_event.phase, CapturePhase::Idle);
    assert_eq!(cancel_event.intent_id.as_deref(), Some("second-event"));
    assert!(cancel_event.artifact_id.is_some());
}

#[test]
fn reserving_a_new_capture_preserves_an_older_artifact_until_lease() {
    let backend = FakeBackend::sequence([speech_capture(), PlayBehavior::NoCallback]);
    let coordinator = spawn_coordinator(backend, test_policy());
    let capture_owner = owner("overlay");
    let first = begin(&coordinator, capture_owner.clone(), "artifact-a");
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "artifact-a".to_owned(),
            session_id: first.session_id,
        })
        .unwrap();
    coordinator
        .reserve(
            capture_owner.clone(),
            intent("capture-b", CapturePurpose::PushToTalk),
        )
        .unwrap();

    assert_eq!(artifact.intent_id, "artifact-a");
    let _lease = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();
    coordinator
        .cancel(CancelCapture {
            owner: capture_owner,
            intent_id: "capture-b".to_owned(),
            session_id: None,
            reason: "user_cancelled",
        })
        .unwrap();
}

#[test]
fn normalized_size_admits_device_pcm_above_artifact_cap() {
    let (backend, _) = FakeBackend::immediate(PlayBehavior::Samples(vec![0.25; 48_000]));
    let policy = AudioCapturePolicy {
        maximum_artifact_bytes: 32_100,
        ..test_policy()
    };
    let coordinator = spawn_coordinator(backend, policy);
    let session = begin(&coordinator, owner("overlay"), "normalized-cap");
    let artifact = coordinator
        .stop(StopCapture {
            owner: owner("overlay"),
            intent_id: "normalized-cap".into(),
            session_id: session.session_id,
        })
        .expect("one second normalizes below the cap");
    assert_eq!(artifact.byte_size, 32_044);
}

fn spawn_with_event_channel(
    backend: FakeBackend,
    policy: AudioCapturePolicy,
) -> (DesktopAudioCapture, mpsc::Receiver<CaptureEvent>) {
    let (tx, rx) = mpsc::channel();
    let coordinator = DesktopAudioCapture::start_with_backend(
        backend,
        policy,
        std::sync::Arc::new(move |event| {
            let _ = tx.send(event);
        }),
    )
    .unwrap();
    (coordinator, rx)
}

fn wait_for_outcome(
    events: &mpsc::Receiver<CaptureEvent>,
    outcome: &'static str,
    timeout: Duration,
) -> (CaptureEvent, Instant) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = events
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("expected {outcome} event before timeout"));
        if event.outcome == outcome {
            return (event, Instant::now());
        }
    }
}

#[test]
fn sealed_idle_artifact_expires_autonomously_within_deadline_bounds() {
    let (backend, _) = FakeBackend::immediate(speech_capture());
    let mut policy = test_policy();
    policy.artifact_ttl = Duration::from_millis(100);
    let (coordinator, events) = spawn_with_event_channel(backend, policy.clone());
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "idle-autonomous");

    let before_stop = Instant::now();
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "idle-autonomous".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();
    let after_stop = Instant::now();

    let (expired, expired_at) = wait_for_outcome(
        &events,
        "artifact_expired",
        policy.artifact_ttl + Duration::from_secs(1),
    );
    assert!(
        expired_at >= before_stop + policy.artifact_ttl,
        "artifact expired earlier than its real TTL deadline"
    );
    assert!(
        expired_at <= after_stop + policy.artifact_ttl + Duration::from_secs(1),
        "artifact expired more than one second after its real TTL deadline"
    );
    assert_eq!(expired.phase, CapturePhase::Idle);
    assert_eq!(expired.artifact_count, 0);
    assert_eq!(
        coordinator
            .lease_artifact(capture_owner, artifact.artifact_id)
            .unwrap_err()
            .code,
        CaptureErrorCode::ArtifactExpired
    );
}

#[test]
fn retained_release_recomputes_idle_deadline_without_intervening_command() {
    let (backend, _) = FakeBackend::immediate(speech_capture());
    let mut policy = test_policy();
    policy.artifact_ttl = Duration::from_secs(60);
    policy.lease_ttl = Duration::from_secs(60);
    policy.release_ttl = Duration::from_millis(100);
    let (coordinator, events) = spawn_with_event_channel(backend, policy.clone());
    let capture_owner = owner("overlay");
    let session = begin(&coordinator, capture_owner.clone(), "retained-release");
    let artifact = coordinator
        .stop(StopCapture {
            owner: capture_owner.clone(),
            intent_id: "retained-release".to_owned(),
            session_id: session.session_id,
        })
        .unwrap();

    let lease = coordinator
        .lease_artifact(capture_owner.clone(), artifact.artifact_id.clone())
        .unwrap();
    coordinator
        .read_artifact(
            capture_owner.clone(),
            artifact.artifact_id.clone(),
            lease.lease_id.clone(),
        )
        .unwrap();

    let before_release = Instant::now();
    coordinator
        .release_artifact(ArtifactReleaseRequest {
            owner: capture_owner.clone(),
            artifact_id: artifact.artifact_id.clone(),
            lease_id: lease.lease_id.clone(),
            disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
        })
        .unwrap();
    let after_release = Instant::now();

    let (expired, expired_at) = wait_for_outcome(
        &events,
        "artifact_expired",
        policy.release_ttl + Duration::from_secs(1),
    );
    assert!(
        expired_at >= before_release + policy.release_ttl,
        "retained artifact expired earlier than its reset TTL deadline"
    );
    assert!(
        expired_at <= after_release + policy.release_ttl + Duration::from_secs(1),
        "retained artifact expired more than one second after its reset TTL deadline"
    );
    assert_eq!(expired.phase, CapturePhase::Idle);
    assert_eq!(expired.artifact_count, 0);
    assert_eq!(
        coordinator
            .read_artifact(
                capture_owner.clone(),
                artifact.artifact_id.clone(),
                lease.lease_id,
            )
            .err()
            .expect("expired artifact read must fail")
            .code,
        CaptureErrorCode::ArtifactExpired
    );
    assert_eq!(
        coordinator
            .lease_artifact(capture_owner, artifact.artifact_id)
            .unwrap_err()
            .code,
        CaptureErrorCode::ArtifactExpired
    );
}

#[test]
fn next_reap_at_reports_only_actionable_deadlines_and_advances_past_reap() {
    let mut policy = test_policy();
    policy.artifact_ttl = Duration::from_secs(60);
    policy.lease_ttl = Duration::from_secs(45);
    policy.release_ttl = Duration::from_secs(30);
    let mut store = ArtifactStore::new(&policy);
    let capture_owner = owner("overlay");
    let bundle = |id: &str| BundleIdentity {
        route: None,
        replacements: Default::default(),
        owner: capture_owner.clone(),
        artifact_id: id.to_owned(),
        session_id: format!("session-{id}"),
        intent_id: format!("intent-{id}"),
        purpose: CapturePurpose::PushToTalk,
    };
    let reap_and_check = |store: &mut ArtifactStore, now: Instant| {
        store.reap(now);
        assert!(
            store.next_reap_at().is_none_or(|deadline| deadline > now),
            "next_reap_at must be absent or strictly later than now after reap"
        );
    };

    assert_eq!(store.next_reap_at(), None);
    let t0 = Instant::now();

    // Recording entries produce no deadline even when leased or past idle TTL.
    store.create(bundle("recording"), t0).unwrap();
    assert_eq!(store.next_reap_at(), None);
    let _recording_lease = store.lease(&capture_owner, "recording", t0).unwrap();
    assert_eq!(store.next_reap_at(), None);
    reap_and_check(&mut store, t0 + Duration::from_secs(100));
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), None);

    // Abandoned (discarded while recording with an active lease) uses the lease expiry.
    let t1 = t0 + Duration::from_secs(100);
    let _abandoned_lease = store.lease(&capture_owner, "recording", t1).unwrap();
    store.discard(&capture_owner, "recording").unwrap();
    let abandoned_deadline = t1 + policy.lease_ttl;
    assert_eq!(store.next_reap_at(), Some(abandoned_deadline));
    reap_and_check(&mut store, t1 + Duration::from_secs(20));
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), Some(abandoned_deadline));
    reap_and_check(&mut store, abandoned_deadline);
    assert_eq!(store.usage().0, 0);
    assert_eq!(store.next_reap_at(), None);

    // Sealed available entry: lease shorter than idle TTL does not advance deadline;
    // leases longer than idle TTL protect audio and set deadline to the latest lease expiry.
    let t2 = t1 + Duration::from_secs(50);
    store.create(bundle("sealed"), t2).unwrap();
    store.seal(&capture_owner, "sealed", 1_000, t2, t2).unwrap();
    let sealed_deadline = t2 + policy.artifact_ttl;
    assert_eq!(store.next_reap_at(), Some(sealed_deadline));

    let _short_lease = store.lease(&capture_owner, "sealed", t2).unwrap();
    assert_eq!(store.next_reap_at(), Some(sealed_deadline));
    let short_expiry = t2 + policy.lease_ttl;
    reap_and_check(&mut store, short_expiry);
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), Some(sealed_deadline));

    let l1_at = t2 + Duration::from_secs(50);
    let _l1 = store.lease(&capture_owner, "sealed", l1_at).unwrap();
    let l2_at = t2 + Duration::from_secs(55);
    let l2 = store.lease(&capture_owner, "sealed", l2_at).unwrap();
    let l1_expiry = l1_at + policy.lease_ttl;
    let l2_expiry = l2_at + policy.lease_ttl;
    assert_eq!(store.next_reap_at(), Some(l2_expiry));

    // Past idle TTL, active leases still protect the entry and keep the deadline at the latest expiry.
    reap_and_check(&mut store, sealed_deadline);
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), Some(l2_expiry));

    // When the earlier lease expires, the later lease still protects the entry and sets the deadline.
    reap_and_check(&mut store, l1_expiry);
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), Some(l2_expiry));

    // Retained release resets idle expiry and updates next_reap_at.
    let release_at = l1_expiry + Duration::from_secs(1);
    store
        .release(ArtifactRelease {
            owner: &capture_owner,
            artifact_id: "sealed",
            lease_id: &l2.lease_id,
            retain_until_idle_expiry: true,
            now: release_at,
        })
        .unwrap();
    let reset_deadline = release_at + policy.release_ttl;
    assert_eq!(store.next_reap_at(), Some(reset_deadline));
    reap_and_check(&mut store, reset_deadline);
    assert_eq!(store.usage().0, 0);
    assert_eq!(store.next_reap_at(), None);

    // Unavailable sealed entry (discarded while leased) uses lease expiry even when earlier than idle TTL.
    let t3 = reset_deadline + Duration::from_secs(10);
    store.create(bundle("unavailable"), t3).unwrap();
    store
        .seal(&capture_owner, "unavailable", 1_000, t3, t3)
        .unwrap();
    let _unavail_lease = store.lease(&capture_owner, "unavailable", t3).unwrap();
    store.discard(&capture_owner, "unavailable").unwrap();
    let unavail_deadline = t3 + policy.lease_ttl;
    assert_eq!(store.next_reap_at(), Some(unavail_deadline));
    reap_and_check(&mut store, unavail_deadline);
    assert_eq!(store.usage().0, 0);
    assert_eq!(store.next_reap_at(), None);

    // Multiple entries: earliest actionable deadline wins and recording entries are ignored.
    let t4 = unavail_deadline + Duration::from_secs(10);
    store.create(bundle("rec-2"), t4).unwrap();
    store.create(bundle("early"), t4).unwrap();
    store.seal(&capture_owner, "early", 1_000, t4, t4).unwrap();
    let t4_late = t4 + Duration::from_secs(10);
    store.create(bundle("late"), t4_late).unwrap();
    store
        .seal(&capture_owner, "late", 1_000, t4_late, t4_late)
        .unwrap();
    assert_eq!(store.next_reap_at(), Some(t4 + policy.artifact_ttl));
    reap_and_check(&mut store, t4 + policy.artifact_ttl);
    assert_eq!(store.usage().0, 2);
    assert_eq!(store.next_reap_at(), Some(t4_late + policy.artifact_ttl));
    reap_and_check(&mut store, t4_late + policy.artifact_ttl);
    assert_eq!(store.usage().0, 1);
    assert_eq!(store.next_reap_at(), None);
}
