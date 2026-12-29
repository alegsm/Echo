mod capture;
mod deadline;
mod dispatch;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod fallback;
// The fake local engine exists only where a local model can run. The live tests also run elsewhere.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[path = "fallback_elsewhere.rs"]
mod fallback;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod fallback_delivery;
mod live;
mod live_confirmation;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod live_fallback;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod local;
mod preview;
mod registry;
mod release;
mod repair_lifecycle;
mod repeat_gesture;
mod seam;

use super::{
    maintain_lease, transcribe_segment_with, CaptureDictation, CaptureDictations, TestDeadlines,
};

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio::{AudioArtifactMetadata, AudioSegment, CapturePurpose, NativeAudioArtifact};
use crate::providers::{ProviderId, SegmentConfidence, TranscriptionEdges, TranscriptionResult};
use crate::services::dictation::usage::RecordingUsage;
use crate::services::dictation::{
    FrozenJobSettings, JobRequest, PartialTranscriptEvent, SegmentProvider, SegmentedDictation,
    SttJobError, SttJobErrorCode, SttJobStage,
};
use crate::services::polish::{Correction, Instructions, Polish, Ready};
use crate::services::transcription_jobs::TranscriptionJobs;

/// The usage saved with an entry: how complete its speech is and what is known of its correction,
/// then the model, purpose, outcome and samples of each RUN.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn saved_usage(db: &std::path::Path, id: &str) -> (String, Vec<String>) {
    let db = rusqlite::Connection::open(db).unwrap();
    let read = |sql: &str| -> Vec<String> {
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([id], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let entry = read(
        "SELECT speech_coverage||' '||correction_state FROM transcript_usage WHERE transcript_id=?1",
    );
    (entry.concat(), saved_attempts(&db, id, "="))
}

/// What is saved of the corrections of an entry: its state and coverage, then each request in the
/// order they started, and then the known quantities of those requests by kind.
fn saved_corrections(db: &std::path::Path, id: &str) -> Vec<String> {
    let db = rusqlite::Connection::open(db).unwrap();
    [
        "SELECT correction_state||' '||correction_coverage FROM transcript_usage
         WHERE transcript_id=?1",
        "SELECT provider||' '||model||' '||mode||' '||purpose||' '||outcome||' '||charge_state
         FROM transcript_usage_attempts WHERE transcript_id=?1 AND stage='correction'
         ORDER BY rowid",
        "SELECT kind||' '||value||' '||source FROM transcript_usage_units
         JOIN transcript_usage_attempts USING(transcript_id,attempt_id)
         WHERE transcript_id=?1 AND stage='correction' AND value IS NOT NULL ORDER BY kind",
    ]
    .iter()
    .flat_map(|sql| {
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([id], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>()
    })
    .collect()
}

/// Checks that History holds exactly one hosted request for each of `purposes` for the entry `id`,
/// whatever else it knows of them, and the `original` that undo gives back, if there is one.
fn check_drafted(db: &std::path::Path, id: &str, purposes: &[&str], original: Option<&str>) {
    let row = |purpose| format!("groq openai/gpt-oss-20b live {purpose} succeeded possible");
    let rows = Vec::from_iter(purposes.iter().map(row));
    assert_eq!(saved_corrections(db, id)[1..=rows.len()], rows);
    let db = rusqlite::Connection::open(db).unwrap();
    let mut query = db
        .prepare(
            "SELECT attempt_id FROM transcript_usage_attempts
             WHERE transcript_id=?1 AND stage='correction'",
        )
        .unwrap();
    let ids = query.query_map([id], |row| row.get(0)).unwrap();
    let ids: Vec<String> = ids.map(Result::unwrap).collect();
    let distinct = std::collections::BTreeSet::from_iter(&ids);
    assert_eq!((ids.len(), distinct.len()), (rows.len(), rows.len()));
    let mut query = db
        .prepare("SELECT text FROM transcript_originals WHERE transcript_id=?1")
        .unwrap();
    let kept = query.query_map([id], |row| row.get(0)).unwrap();
    let kept: Vec<String> = kept.map(Result::unwrap).collect();
    assert_eq!(kept, Vec::from_iter(original));
}

/// Saves the corrections of a recording with an entry in a History of its own and gives what
/// [`saved_corrections`] finds there. Each of the `calls` requests that the fake model received has
/// one row with an ID of its own.
fn stored_corrections(usage: &RecordingUsage, calls: usize) -> Vec<String> {
    use crate::storage::{test_support, UsageCoverage};
    let record = test_support::transcript("id", "9998-01-01T00:00:00Z");
    let mut noted = usage.snapshot(&record, false, None);
    // The entry stands for any speech, so it takes none of what this recording sent for it.
    noted.attempts.clear();
    noted.speech = UsageCoverage::Incomplete;
    assert!(noted.is_valid(&record, false));
    let ids = noted.corrections.iter().map(|sent| sent.id.to_string());
    let ids = std::collections::BTreeSet::from_iter(ids);
    assert_eq!((noted.corrections.len(), ids.len()), (calls, calls));
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = test_support::initialized(&path);
    let write = storage.corrected_transcript_writer(record.text.clone(), None, Some(noted));
    write(record).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let mut query = db
        .prepare("SELECT attempt_id FROM transcript_usage_attempts ORDER BY attempt_id")
        .unwrap();
    let saved = query.query_map([], |row| row.get(0)).unwrap();
    assert!(saved.map(Result::<String, _>::unwrap).eq(ids));
    saved_corrections(&path, "id")
}

/// What [`saved_corrections`] gives for requests to a local model without any counts. Each of
/// `sent` is the mode, the purpose and the outcome of one.
fn local_corrections(model: &str, sent: &[&str]) -> Vec<String> {
    let sent = sent.iter().map(|sent| format!("local {model} {sent} free"));
    std::iter::once("attempted complete".into())
        .chain(sent)
        .collect()
}

/// The model, purpose, outcome and samples of each speech request to a provider saved with an entry.
/// Nothing promises the order of these rows, so they come `sorted`, with every duplicate.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn saved_requests(db: &std::path::Path, id: &str) -> Vec<String> {
    let db = rusqlite::Connection::open(db).unwrap();
    sorted(saved_attempts(&db, id, "<>"))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn sorted(rows: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut rows = Vec::from_iter(rows);
    rows.sort();
    rows
}

/// The speech attempts whose provider `is` the local one or not, in the order they were noted. One without
/// its samples fails the test.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn saved_attempts(db: &rusqlite::Connection, id: &str, is: &str) -> Vec<String> {
    let mut query = db
        .prepare(&format!(
            "SELECT model||' '||purpose||' '||outcome||' '||value FROM transcript_usage_attempts
             LEFT JOIN (SELECT * FROM transcript_usage_units WHERE kind='submitted_samples_16khz')
             USING(transcript_id,attempt_id)
             WHERE transcript_id=?1 AND stage='speech' AND provider{is}'local'
             ORDER BY transcript_usage_attempts.rowid"
        ))
        .unwrap();
    let rows = query.query_map([id], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// Without a saved local fallback, and with one.
const FALLBACKS: [bool; 2] = [false, true];

/// Runs a live test with both saved choices.
fn with_each_fallback(test: impl AsyncFn(bool)) {
    for fallback in FALLBACKS {
        // Shown only when the test fails.
        println!("saved fallback: {fallback}");
        crate::services::dictation::live::tests::harness::run(test(fallback));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum UploadKind {
    Piece(u8),
    Pair(u8),
    Whole,
}

struct Upload {
    kind: UploadKind,
    settings: FrozenJobSettings,
    audio: Arc<[u8]>,
}

#[derive(Default)]
struct FakeProvider {
    /// Every request with its audio, recorded only when a test supplies the list.
    uploads: Option<Mutex<Vec<Upload>>>,
    protected_audio: Mutex<Vec<Arc<[u8]>>>,
    reconstructed: Mutex<Vec<Arc<[u8]>>>,
    pair_calls: Mutex<Vec<(u8, FrozenJobSettings)>>,
    pair_completed: AtomicUsize,
    pair_missing_evidence: bool,
    pair_outcomes: Vec<(u8, Result<String, SttJobError>)>,
    pair_release: Option<Arc<tauri::async_runtime::Mutex<tauri::async_runtime::Receiver<()>>>>,
    edges: Vec<(u8, Option<TranscriptionEdges>)>,
    calls: Mutex<Vec<(u8, FrozenJobSettings)>>,
    completed: AtomicUsize,
    background_completed: Arc<AtomicUsize>,
    background_accepted: Arc<AtomicUsize>,
    whole_calls: Mutex<Vec<FrozenJobSettings>>,
    whole_outcome: Option<Result<String, SttJobError>>,
    whole_release: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    wav_ordinals: bool,
    fail: Option<u8>,
    fail_once: Option<u8>,
    outcomes: Vec<(u8, Result<String, SttJobError>)>,
    out_of_order: bool,
    delay_ms: Option<u64>,
    release: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    release_ordinals: Option<Vec<u8>>,
    preflight_ms: Option<u64>,
    preflights: AtomicUsize,
    preflights_finished: AtomicUsize,
    active: AtomicUsize,
    peak_active: AtomicUsize,
}

impl FakeProvider {
    fn record(&self, kind: UploadKind, settings: &FrozenJobSettings, audio: &Arc<[u8]>) {
        if let Some(uploads) = &self.uploads {
            uploads.lock().unwrap().push(Upload {
                kind,
                settings: settings.clone(),
                audio: audio.clone(),
            });
        }
    }
}

impl SegmentProvider for FakeProvider {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            self.preflights.fetch_add(1, Ordering::SeqCst);
            if let Some(delay) = self.preflight_ms {
                tauri::async_runtime::spawn_blocking(move || {
                    std::thread::sleep(Duration::from_millis(delay))
                })
                .await
                .unwrap();
            }
            self.preflights_finished.fetch_add(1, Ordering::SeqCst);
            if !can_dispatch() {
                return Err(SttJobError::new(
                    SttJobErrorCode::JobCanceled,
                    SttJobStage::Provider,
                    false,
                    "Fixture canceled.",
                ));
            }
            if settings.voice_isolation {
                self.protected_audio.lock().unwrap().push(audio.clone());
            }
            let ordinal = if self.wav_ordinals {
                audio[44]
            } else {
                audio[0]
            };
            self.record(UploadKind::Piece(ordinal), &settings, &audio);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_active.fetch_max(active, Ordering::SeqCst);
            let first_attempt = {
                let mut calls = self.calls.lock().unwrap();
                let first = !calls.iter().any(|(id, _)| *id == ordinal);
                calls.push((ordinal, settings.clone()));
                first
            };
            let release = self.release.clone().filter(|_| {
                self.release_ordinals
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&ordinal))
            });
            let delay = if let Some(delay) = self.delay_ms {
                delay
            } else if self.out_of_order {
                120 - u64::from(ordinal) * 30
            } else {
                80
            };
            let background_completed = self.background_completed.clone();
            let background_accepted = self.background_accepted.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if let Some(release) = release {
                    release.lock().unwrap().recv().unwrap();
                }
                std::thread::sleep(Duration::from_millis(delay));
                if can_dispatch() {
                    background_accepted.fetch_add(1, Ordering::SeqCst);
                }
                background_completed.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .unwrap();
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.completed.fetch_add(1, Ordering::SeqCst);
            if self.fail == Some(ordinal) || (self.fail_once == Some(ordinal) && first_attempt) {
                return Err(SttJobError::new(
                    SttJobErrorCode::ProviderTimeout,
                    SttJobStage::Provider,
                    true,
                    "Fixture timeout.",
                ));
            }
            let transcript = match self.outcomes.iter().find(|(id, _)| *id == ordinal) {
                Some((_, result)) => result.clone()?,
                None => format!("  piece-{ordinal} \n"),
            };
            Ok(TranscriptionResult {
                edges: self
                    .edges
                    .iter()
                    .find(|(id, _)| *id == ordinal)
                    .map_or_else(|| default_edges(hosted(&settings)), |(_, edges)| *edges),
                transcript,
                provider_id: settings.provider_id,
                provider_model: hosted(&settings).model(),
                provider_ms: u128::from(delay),
            })
        })
    }
    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            assert!(can_dispatch());
            if settings.voice_isolation {
                self.reconstructed.lock().unwrap().push(audio.clone());
            }
            let ordinal = audio[44];
            self.record(UploadKind::Pair(ordinal), &settings, &audio);
            self.pair_calls
                .lock()
                .unwrap()
                .push((ordinal, settings.clone()));
            // Noted as a real request is, so a repair that is dropped leaves its outcome.
            let request = crate::storage::HostedUsage::new(hosted(&settings));
            let purpose = crate::storage::UsagePurpose::Repair;
            let submitted = settings.usage.submitted(purpose, None, request);
            if let Some(release) = &self.pair_release {
                release.lock().await.recv().await;
            }
            submitted.settle("succeeded", Default::default());
            self.pair_completed.fetch_add(1, Ordering::SeqCst);
            let text = self
                .pair_outcomes
                .iter()
                .find(|(id, _)| *id == ordinal)
                .map(|(_, outcome)| outcome.clone())
                .unwrap_or_else(|| Err(fixture_error(SttJobErrorCode::ProviderLowConfidence)))?;
            Ok(TranscriptionResult {
                transcript: text,
                edges: default_edges(hosted(&settings)).filter(|_| !self.pair_missing_evidence),
                provider_id: settings.provider_id,
                provider_model: hosted(&settings).model(),
                provider_ms: 1,
            })
        })
    }
    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        audio: NativeAudioArtifact,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            assert!(can_dispatch());
            if settings.voice_isolation {
                self.reconstructed.lock().unwrap().push(audio.whole_wav());
            }
            self.record(UploadKind::Whole, &settings, &audio.whole_wav());
            self.whole_calls.lock().unwrap().push(settings.clone());
            if let Some(release) = self.whole_release.clone() {
                tauri::async_runtime::spawn_blocking(move || {
                    release.lock().unwrap().recv().unwrap();
                })
                .await
                .unwrap();
            }
            if let Some(outcome) = &self.whole_outcome {
                return Ok(TranscriptionResult {
                    edges: default_edges(hosted(&settings)),
                    transcript: outcome.clone()?,
                    provider_id: settings.provider_id,
                    provider_model: hosted(&settings).model(),
                    provider_ms: 1,
                });
            }
            self.transcribe(settings, audio.whole_wav(), can_dispatch)
                .await
                .map(|mut result| {
                    result.transcript = result.transcript.trim().to_string();
                    result
                })
        })
    }
}

fn settings() -> FrozenJobSettings {
    FrozenJobSettings {
        voice_isolation: false,
        correction: None,
        activity: Default::default(),
        local: None,
        fallback: None,
        provider_id: Some(ProviderId::GroqWhisperTurbo),
        live: false,
        saved_key: None,
        language_context: crate::services::dictation::LanguageContext::Fixed("en".into()),
        language: Some("en".into()),
        prompt: Some("original".into()),
        keyterms: Vec::new(),
        options: Default::default(),
        paste_after_transcription: true,
        restore_clipboard: true,
        diagnostics: false,
        usage: Default::default(),
    }
}

fn request() -> JobRequest {
    JobRequest {
        owner: "overlay".into(),
        artifact_id: "artifact".into(),
        session_id: "session".into(),
        intent_id: "intent".into(),
        artifact_intent_id: "intent".into(),
        created_at: "2026-11-01T00:00:00Z".into(),
    }
}

fn audio(count: u8, complete: bool, silent: Option<u8>) -> NativeAudioArtifact {
    NativeAudioArtifact {
        stopped_at: Some(Instant::now()),
        is_complete: complete,
        metadata: AudioArtifactMetadata {
            interrupted: false,
            artifact_id: "artifact".into(),
            session_id: "session".into(),
            intent_id: "intent".into(),
            purpose: CapturePurpose::PushToTalk,
            mime_type: "audio/wav",
            byte_size: count as usize,
            duration_ms: u64::from(count) * 1000,
            sample_rate: 16_000,
            channel_count: 1,
        },
        segments: (0..count)
            .map(|ordinal| AudioSegment {
                protected_samples: None,
                ordinal: u32::from(ordinal),
                cut_kind: crate::audio::SegmentCutKind::QuietWindow,
                duration_ms: 1000,
                bytes: (silent != Some(ordinal)).then(|| Arc::from([ordinal])),
            })
            .collect::<Vec<_>>()
            .into(),
    }
}

fn dictation(
    jobs: &TranscriptionJobs,
    provider: Arc<FakeProvider>,
    current: Arc<Mutex<FrozenJobSettings>>,
) -> Arc<SegmentedDictation> {
    let registry = jobs.clone();
    SegmentedDictation::new(
        request(),
        jobs.clone(),
        provider,
        Arc::new(move |request| {
            registry.admit_initial(request.clone(), current.lock().unwrap().clone())
        }),
    )
}

fn dictation_with_publisher(
    jobs: &TranscriptionJobs,
    provider: Arc<FakeProvider>,
    published: Arc<Mutex<Vec<PartialTranscriptEvent>>>,
) -> Arc<SegmentedDictation> {
    dictation_from(jobs, provider, published, Arc::new(Mutex::new(settings())))
}

/// The same, with settings that a test can still change before the first piece.
fn dictation_from(
    jobs: &TranscriptionJobs,
    provider: Arc<FakeProvider>,
    published: Arc<Mutex<Vec<PartialTranscriptEvent>>>,
    current: Arc<Mutex<FrozenJobSettings>>,
) -> Arc<SegmentedDictation> {
    let registry = jobs.clone();
    SegmentedDictation::new_with_publisher(
        request(),
        jobs.clone(),
        provider,
        Arc::new(move |request| {
            registry.admit_initial(request.clone(), current.lock().unwrap().clone())
        }),
        Arc::new(move |event| published.lock().unwrap().push(event)),
    )
}

/// Turns AI Correction on with `ready`, for every recording of `app` that starts after this.
fn turn_on(app: &impl tauri::Manager<tauri::test::MockRuntime>, ready: Arc<Ready>) {
    let polish = Polish::new(Default::default(), Arc::default(), |_| {});
    polish.permit_fixture(ready);
    assert!(app.manage(polish));
}

/// The recording that starts with these settings may use `ready`, on Low.
fn permit(current: &Mutex<FrozenJobSettings>, ready: Arc<Ready>) {
    current.lock().unwrap().correction = Some(Correction::fixture(ready));
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        tauri::async_runtime::spawn_blocking(|| std::thread::sleep(Duration::from_millis(2)))
            .await
            .unwrap();
    }
}

fn release_audio(duration_ms: u64, pieces: u8) -> NativeAudioArtifact {
    let mut bundle = audio(pieces, true, None);
    bundle.metadata.duration_ms = duration_ms;
    bundle.segments = (0..pieces)
        .map(|ordinal| AudioSegment {
            protected_samples: None,
            ordinal: ordinal.into(),
            cut_kind: crate::audio::SegmentCutKind::QuietWindow,
            duration_ms: duration_ms / u64::from(pieces),
            bytes: Some(Arc::from({
                let mut bytes = crate::audio::encode_wav(&[0.2; 16], 16_000, 1);
                bytes[44] = ordinal;
                bytes
            })),
        })
        .collect::<Vec<_>>()
        .into();
    bundle.metadata.byte_size = bundle
        .segments
        .iter()
        .filter_map(|p| p.bytes.as_ref())
        .map(|p| p.len())
        .sum();
    bundle
}

fn confident_edges() -> TranscriptionEdges {
    let edge = Some(SegmentConfidence {
        avg_logprob: -0.2,
        no_speech_prob: 0.1,
    });
    TranscriptionEdges {
        first: edge,
        last: edge,
    }
}

/// Only Groq reports edge confidence, so the other models return none.
/// The provider a fixture upload is for. A Local job here would be a defect.
fn hosted(settings: &FrozenJobSettings) -> ProviderId {
    settings.hosted_provider().unwrap()
}

/// Named here, not read from `reports_edge_confidence`, so a wider production rule fails the
/// upload counts.
fn default_edges(provider_id: ProviderId) -> Option<TranscriptionEdges> {
    (provider_id == ProviderId::GroqWhisperTurbo).then(confident_edges)
}

fn fixture_error(code: SttJobErrorCode) -> SttJobError {
    SttJobError::new(code, SttJobStage::Provider, true, "Fixture failure.")
}
