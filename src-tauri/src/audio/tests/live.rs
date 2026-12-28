//! What a live dictation takes from the capture: every sample once, as it is recorded, and
//! nothing kept unless a local model may still need it.

use super::fixtures::*;
use crate::audio::resample::normalize_mono;
use crate::audio::wav::{pcm16, pcm16_mono_data};
use crate::audio::*;
use crate::providers::live::{Tail, SAMPLE_RATE};
use crate::services::dictation::live::tests::harness::{ended, waiting, CHUNK};
use crate::services::dictation::live::{
    queue, LiveFailure, LiveInput, LiveQueue, LIVE_DRAIN_TIMEOUT,
};
use crate::services::dictation::FrozenJobSettings;
use crate::storage::{HostedFallback, LocalModel};

const SECOND: usize = SAMPLE_RATE as usize;

fn policy() -> AudioCapturePolicy {
    AudioCapturePolicy {
        minimum_capture_duration: Duration::ZERO,
        minimum_sample_count: 0,
        ..Default::default()
    }
}

pub(super) fn route(fallback: bool, voice_isolation: bool) -> FrozenJobSettings {
    FrozenJobSettings {
        voice_isolation,
        correction: None,
        activity: Default::default(),
        local: None,
        fallback: fallback.then_some(HostedFallback {
            model: LocalModel::Parakeet,
            locale: None,
        }),
        provider_id: Some(crate::providers::ProviderId::DeepgramNova3),
        live: false,
        saved_key: None,
        language_context: crate::services::dictation::LanguageContext::Automatic,
        language: None,
        prompt: None,
        keyterms: Vec::new(),
        options: Default::default(),
        paste_after_transcription: true,
        restore_clipboard: true,
        diagnostics: false,
        usage: Default::default(),
    }
}

/// One live capture on a stopped clock, and the queue its session would read.
struct Recording {
    capture: DesktopAudioCapture,
    events: Arc<Mutex<Vec<CaptureEvent>>>,
    session: String,
    queue: LiveQueue,
    input: LiveInput,
    runtime: tokio::runtime::Runtime,
}

impl Recording {
    fn start(backend: FakeBackend, policy: AudioCapturePolicy, route: FrozenJobSettings) -> Self {
        Self::start_while(backend, policy, route, |_| {})
    }

    /// `meanwhile` runs while the capture starts, and may move the clock of the session.
    fn start_while(
        backend: FakeBackend,
        policy: AudioCapturePolicy,
        route: FrozenJobSettings,
        meanwhile: impl FnOnce(&tokio::runtime::Runtime),
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let (queue, input) = {
            let _clock = runtime.enter();
            let (queue, ingress) = queue(Tail::Padded);
            let control = queue.control();
            (
                queue,
                LiveInput::new(control, ingress, runtime.handle().clone()),
            )
        };
        let (capture, events) = spawn_with_events(backend, policy);
        capture.freeze_time();
        let mut reservation = capture
            .reserve(owner("overlay"), intent("live", CapturePurpose::PushToTalk))
            .unwrap();
        reservation.route = Some(Arc::new(route));
        reservation.live = Some(input.clone());
        let session = std::thread::scope(|scope| {
            let starting = scope.spawn(|| capture.begin(reservation));
            meanwhile(&runtime);
            starting.join().unwrap().unwrap().session_id
        });
        Self {
            capture,
            events,
            session,
            queue,
            input,
            runtime,
        }
    }

    fn request(&self) -> StopCapture {
        StopCapture {
            owner: owner("overlay"),
            intent_id: "live".into(),
            session_id: self.session.clone(),
        }
    }

    fn stop(&self) -> Result<AudioArtifactMetadata, CaptureError> {
        self.capture.stop(self.request())
    }

    fn read(&self, metadata: &AudioArtifactMetadata) -> NativeAudioArtifact {
        let id = metadata.artifact_id.clone();
        let lease = self.capture.lease_artifact(owner("overlay"), id.clone());
        self.capture
            .read_artifact(owner("overlay"), id, lease.unwrap().lease_id)
            .unwrap()
    }

    fn sent(&mut self) -> Vec<i16> {
        waiting(&mut self.queue).concat()
    }

    fn outcomes(&self) -> Vec<&'static str> {
        let events = self.events.lock().unwrap();
        events.iter().map(|event| event.outcome).collect()
    }
}

/// Loud enough to be speech, and no two neighbors alike.
fn speech(samples: usize) -> Vec<f32> {
    (0..samples)
        .map(|i| 0.2 + 0.1 * (i as f32 * 0.031).sin())
        .collect()
}

fn quantized(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|sample| pcm16(*sample)).collect()
}

fn padded(mut samples: Vec<i16>) -> Vec<i16> {
    samples.resize(samples.len().next_multiple_of(CHUNK), 0);
    samples
}

fn kept_samples(audio: &NativeAudioArtifact) -> Vec<i16> {
    let whole = audio.whole_wav();
    let pairs = pcm16_mono_data(&whole).unwrap().chunks_exact(2);
    pairs
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

// Keep: the provider hears the recording from its first sample to its last, and without a local
// fallback nothing else of it exists anywhere.
#[test]
fn live_audio_is_the_whole_recording_and_leaves_only_its_metadata_behind() {
    for (rate, channels) in [(48_000, 2), (44_100, 1)] {
        let (backend, input) = FakeBackend::continuous();
        let backend = backend.with_format(rate, channels);
        let mut live = Recording::start(backend, policy(), route(false, false));
        // Quiet first, so that a lost beginning would show.
        let mut samples = vec![0.; 9_001 * usize::from(channels)];
        samples.extend(speech(70_003 * usize::from(channels)));
        for chunk in samples.chunks(1_237) {
            input.feed_samples(&live.capture, chunk);
        }
        let metadata = live.stop().unwrap();
        let expected = padded(quantized(&normalize_mono(&samples, rate, channels)));
        let sent = live.sent();
        assert_eq!(sent.len(), expected.len(), "{rate}");
        assert!(sent == expected, "{rate}: a sample differs");
        assert_eq!(metadata.byte_size, 0);
        assert_eq!(metadata.duration_ms, 79_004 * 1_000 / u64::from(rate));
        assert_eq!((metadata.sample_rate, metadata.channel_count), (16_000, 1));
        let audio = live.read(&metadata);
        assert!(audio.is_complete && audio.stopped_at.is_some());
        assert!(audio.segments.is_empty(), "a live recording built a piece");
        assert!(!live.outcomes().contains(&"segment_closed"));
    }
}

#[test]
fn a_waiting_live_dictation_holds_at_most_its_queue_and_two_chunks() {
    let (backend, input) = FakeBackend::continuous();
    let backend = backend.with_format(SAMPLE_RATE, 1);
    let mut live = Recording::start(backend, policy(), route(false, false));
    for _ in 0..12 {
        input.feed_samples(&live.capture, &speech(SECOND));
    }
    assert_eq!(ended(&live.queue), None, "twelve seconds fit");
    input.feed_samples(&live.capture, &speech(SECOND));
    assert_eq!(ended(&live.queue), Some(LiveFailure::Overflow));
    let chunks = waiting(&mut live.queue);
    let queued: usize = chunks.iter().map(Vec::capacity).sum();
    // The chunk being filled, and the one the session has taken.
    let samples = queued + live.input.filling() + CHUNK;
    assert_eq!(samples * size_of::<i16>(), 390_400);
}

#[test]
fn a_local_fallback_keeps_the_same_samples_in_bounded_pieces() {
    let (backend, input) = FakeBackend::continuous();
    let backend = backend.with_format(48_000, 1);
    let mut live = Recording::start(backend, policy(), route(true, false));
    let mut samples = vec![0.; 24_000];
    samples.extend(speech(48_000 * 13 + 77));
    samples.extend(vec![0.; 48_000]);
    samples.extend(speech(48_000 * 3));
    for chunk in samples.chunks(4_801) {
        input.feed_samples(&live.capture, chunk);
    }
    let metadata = live.stop().unwrap();
    let expected = quantized(&normalize_mono(&samples, 48_000, 1));
    let audio = live.read(&metadata);
    assert!(kept_samples(&audio) == expected, "a kept sample differs");
    let pieces = &audio.segments;
    assert!(pieces.len() > 2);
    assert!(pieces
        .iter()
        .all(|piece| piece.bytes.as_ref().unwrap().len() <= 44 + 12 * SECOND * 2));
    assert_eq!(metadata.byte_size, expected.len() * 2 + 44 * pieces.len());
    // This session fell behind, and what the capture kept is whole all the same.
    assert_eq!(ended(&live.queue), Some(LiveFailure::Overflow));
    let sent = live.sent();
    assert!(sent == expected[..sent.len()], "a sent sample differs");
    assert!(!live.outcomes().contains(&"segment_closed"));
}

#[test]
fn a_recording_without_speech_ends_and_gives_a_local_fallback_nothing() {
    for (fallback, pieces) in [(false, 0), (true, 1)] {
        let (backend, input) = FakeBackend::continuous();
        let backend = backend.with_format(SAMPLE_RATE, 1);
        let live = Recording::start(backend, policy(), route(fallback, false));
        input.feed_samples(&live.capture, &[0.001; SECOND]);
        // A click is no speech.
        input.feed_samples(&live.capture, &[0.4; 600]);
        input.feed_samples(&live.capture, &[0.001; SECOND]);
        let audio = live.read(&live.stop().unwrap());
        assert_eq!(audio.segments.len(), pieces);
        assert!(audio.segments.iter().all(|piece| piece.bytes.is_none()));
        assert_eq!(audio.metadata.byte_size, 0);
    }
}

// Keep: six hundred seconds with a fallback stay inside the budget of a recorded dictation.
#[test]
fn ten_minutes_with_a_local_fallback_stay_within_the_recording_budget() {
    let (backend, input) = FakeBackend::continuous();
    let backend = backend.with_format(SAMPLE_RATE, 1);
    let mut live = Recording::start(backend, policy(), route(true, false));
    let second = speech(SECOND);
    let mut sent = 0;
    for _ in 0..600 {
        input.feed_samples(&live.capture, &second);
        sent += live.sent().len();
    }
    let metadata = live.stop().unwrap();
    assert_eq!(sent + live.sent().len(), 600 * SECOND);
    let audio = live.read(&metadata);
    let kept: usize = audio
        .segments
        .iter()
        .map(|piece| piece.bytes.as_ref().unwrap().len())
        .sum();
    assert_eq!(kept, 600 * SECOND * 2 + 44 * audio.segments.len());
    assert!(kept <= policy().maximum_artifact_bytes);
    assert_eq!(policy().maximum_artifact_bytes, 19_213_846);
}

#[test]
fn the_stop_reaches_the_dictation_before_the_stream_closes() {
    let (mut backend, input) = FakeBackend::continuous();
    let (closing, close) = backend.block_drop();
    let live = Recording::start(
        backend.with_format(SAMPLE_RATE, 1),
        policy(),
        route(false, false),
    );
    input.feed_samples(&live.capture, &speech(SECOND));
    let control = live.queue.control();
    assert!(control.stopped().is_none());
    std::thread::scope(|scope| {
        let stopping = scope.spawn(|| live.stop());
        closing.recv().unwrap();
        let stopped = control.stopped().is_some();
        close.send(()).unwrap();
        assert!(stopped, "the drain began only after the stream closed");
        assert!(stopping.join().unwrap().is_ok());
    });
}

// Keep: a microphone that opens slowly takes nothing from the provider's time after the recording. That
// time runs from the limit of this capture, or from an earlier stop.
#[test]
fn a_slow_microphone_does_not_shorten_the_time_after_the_recording() {
    use tokio::time::{advance, Instant};
    let seconds = Duration::from_secs;
    for limit in [seconds(600), seconds(20)] {
        for stops_after in [None, Some(seconds(5))] {
            let limits = AudioCapturePolicy {
                maximum_capture_duration: limit,
                ..policy()
            };
            let (backend, opening, open, _) = FakeBackend::blocked();
            let live = Recording::start_while(backend, limits, route(false, false), |clock| {
                opening.recv().unwrap();
                clock.block_on(advance(seconds(2)));
                open.send(()).unwrap();
            });
            live.runtime.block_on(async {
                let started = Instant::now();
                if let Some(after) = stops_after {
                    advance(after).await;
                    live.stop().unwrap();
                }
                let ended = live.queue.until(std::future::pending::<()>()).await;
                assert_eq!(ended, Err(LiveFailure::DrainTimeout));
                let recorded = stops_after.unwrap_or(limit);
                assert_eq!(started.elapsed(), recorded + LIVE_DRAIN_TIMEOUT);
            });
        }
    }
}

#[test]
fn lost_audio_an_interruption_and_a_cancellation_each_end_the_dictation() {
    let lost = {
        let (backend, input) = FakeBackend::continuous();
        let small = AudioCapturePolicy {
            pcm_headroom: types::PcmHeadroom::Bytes(8_192),
            ..policy()
        };
        let live = Recording::start(backend, small, route(true, false));
        input.feed_samples(&live.capture, &speech(8_192));
        ended(&live.queue)
    };
    assert_eq!(lost, Some(LiveFailure::CaptureLost));

    let (backend, input) = FakeBackend::continuous();
    let live = Recording::start(backend, policy(), route(true, false));
    input.feed_samples(&live.capture, &speech(48_000));
    input.notify(&live.capture, [cpal::ErrorKind::DeviceNotAvailable]);
    assert_eq!(ended(&live.queue), Some(LiveFailure::Canceled));
    let failed = event_with_outcome(&live.events, "stop_failed");
    assert_eq!(failed.error, Some(CaptureErrorCode::DeviceUnavailable));
    assert!(failed.interrupted);
    assert_eq!(live.capture.snapshot().unwrap().artifact_count, 0);

    let (backend, input) = FakeBackend::continuous();
    let live = Recording::start(backend, policy(), route(true, false));
    input.feed_samples(&live.capture, &speech(48_000));
    live.capture
        .cancel(CancelCapture {
            owner: owner("overlay"),
            intent_id: "live".into(),
            session_id: None,
            reason: "test",
        })
        .unwrap();
    assert_eq!(live.capture.snapshot().unwrap().artifact_count, 0);
    assert_eq!(ended(&live.queue), Some(LiveFailure::Canceled));
}

#[test]
fn a_recording_too_short_to_send_ends_its_dictation() {
    let (backend, input) = FakeBackend::continuous();
    let live = Recording::start(backend, Default::default(), route(false, false));
    input.feed_samples(&live.capture, &speech(48_000));
    let error = live.stop().unwrap_err();
    assert_eq!(error.code, CaptureErrorCode::RecordingTooShort);
    assert_eq!(ended(&live.queue), Some(LiveFailure::Canceled));
}

#[test]
fn a_dictation_that_is_over_stops_its_capture_once_the_recording_is_long_enough() {
    let (backend, input) = FakeBackend::continuous();
    let live = Recording::start(backend, Default::default(), route(false, false));
    input.feed_samples(&live.capture, &speech(48_000));
    live.queue.control().end_capture();
    live.capture.advance_time(Duration::from_millis(299));
    let phase = live.capture.snapshot().unwrap().phase;
    assert_eq!(phase, CapturePhase::Recording);
    live.capture.advance_time(Duration::from_millis(1));
    let phase = live.capture.snapshot().unwrap().phase;
    assert_eq!(phase, CapturePhase::Idle);
    // The user's stop finds the same sealed recording.
    assert!(live.stop().is_ok());
    assert!(live.outcomes().contains(&"artifact_created"));
}

#[test]
fn only_a_live_capture_names_its_artifact_with_the_first_callback() {
    let live = Recording::start(FakeBackend::continuous().0, policy(), route(false, false));
    let first = event_with_outcome(&live.events, "first_callback");
    let sealed = live.stop().unwrap();
    assert_eq!(first.artifact_id, Some(sealed.artifact_id));
    let (capture, events) = spawn_with_events(FakeBackend::continuous().0, policy());
    begin(&capture, owner("overlay"), "recorded");
    let first = event_with_outcome(&events, "first_callback");
    assert_eq!(first.artifact_id, None);
}

// Keep: what isolation rejected never leaves the device and is not kept for a local model.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn isolated_live_audio_sends_the_whole_timeline_with_rejected_samples_at_zero() {
    // Hum, voice, hum, voice, hum. Voice starts after one second.
    let samples: Vec<f32> = (0..5 * SECOND)
        .map(|i| match i / (SECOND / 2) {
            2 | 3 | 6 | 7 => vowel(i),
            _ => 0.05 * (i as f32 * 0.02).sin(),
        })
        .collect();
    // After what is kept behind the first voice, and before what is kept ahead of the second.
    let hum = 40_000..42_000;
    let mut isolated = Vec::new();
    let mut isolation = crate::audio::isolation::Isolation::new(SAMPLE_RATE, 1).unwrap();
    isolation
        .push(&samples, |window| {
            isolated.extend(quantized(window.samples))
        })
        .unwrap();
    let audible = isolated[hum.clone()].iter().any(|sample| *sample != 0);
    assert!(audible, "without the mask, the hum would be sent");

    let (backend, input) = FakeBackend::continuous();
    let backend = backend.with_format(SAMPLE_RATE, 1);
    let mut live = Recording::start(backend, policy(), route(true, true));
    let begun = event_with_outcome(&live.events, "first_callback");
    assert_eq!(begun.phase, CapturePhase::Recording);
    assert!(begun.voice_isolation_active);
    for chunk in samples.chunks(333) {
        input.feed_samples(&live.capture, chunk);
    }
    let audio = live.read(&live.stop().unwrap());
    let sent = live.sent();
    assert_eq!(sent.len(), samples.len());
    assert!(sent[hum].iter().all(|sample| *sample == 0), "hum was sent");
    // The unit answers two runs a little differently, so what this one kept is the reference.
    let mut kept = vec![0; samples.len()];
    for piece in audio.segments.iter() {
        if let Some(bytes) = &piece.bytes {
            let pcm = pcm16_mono_data(bytes).unwrap().chunks_exact(2);
            for (at, pair) in piece.protected_samples.clone().unwrap().zip(pcm) {
                kept[at] = i16::from_le_bytes([pair[0], pair[1]]);
            }
        }
    }
    assert!(kept.iter().any(|sample| *sample != 0), "no voice was kept");
    assert!(
        sent == kept,
        "a sample was sent that was not kept, or the reverse"
    );
}
