pub(crate) mod corrections;
pub(crate) mod fallback;
mod hosted_drafts;
pub(crate) mod hosted_wait;
mod incremental;
pub(crate) mod live;
pub(crate) mod replacements;
mod stitching;
pub(crate) mod usage;
use corrections::{Choices, Corrections, HostedAnswer, Published};
pub(crate) use hosted_drafts::{AcceptDraft, DraftTag};
use stitching::{Origin, Piece, Span};

use replacements::{Matcher, Transcript};
use stitching::{clean_seam, stitch, strip_edge_ellipses};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;

use super::transcription_jobs::{job_canceled, TranscriptionJobs};
use crate::audio::{NativeAudioArtifact, SegmentCutKind};
use crate::providers::{live as live_providers, ProviderId, TranscriptionResult};
use crate::storage::UsagePurpose;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SttJobStage {
    Settings,
    Credential,
    Artifact,
    Provider,
    Local,
    History,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SttJobErrorCode {
    InvalidJob,
    JobCanceled,
    TooManyJobs,
    UnsupportedProvider,
    /// Hosted is active with a removed model, so the user must choose another one.
    HostedModelRequired,
    MissingProviderKey,
    CredentialUnavailable,
    ProviderCredentialRejected,
    ArtifactNotFound,
    ArtifactExpired,
    ArtifactBusy,
    InvalidAudio,
    ProviderTimeout,
    ProviderFailed,
    ProviderInvalidResponse,
    ProviderEmptyTranscript,
    ProviderLowConfidence,
    ProviderSilence,
    LocalFailed,
    HistoryWriteFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SttJobError {
    pub code: SttJobErrorCode,
    pub stage: SttJobStage,
    pub retryable: bool,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<LocalRecovery>,
    /// Why the local fallback of a Hosted recording produced no text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<fallback::Failure>,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRecovery {
    pub destination_epoch: u64,
    pub token: String,
    pub expires_in_ms: u64,
    /// The retry repeats the local fallback of a Hosted recording.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

impl std::fmt::Debug for LocalRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalRecovery(<redacted>)")
    }
}

impl SttJobError {
    pub const fn new(
        code: SttJobErrorCode,
        stage: SttJobStage,
        retryable: bool,
        message: &'static str,
    ) -> Self {
        Self {
            code,
            stage,
            retryable,
            message,
            recovery: None,
            fallback: None,
        }
    }

    pub const fn invalid() -> Self {
        Self::new(
            SttJobErrorCode::InvalidJob,
            SttJobStage::Settings,
            false,
            "Transcription job identifiers are invalid.",
        )
    }

    pub const fn hosted_model_required() -> Self {
        Self::new(
            SttJobErrorCode::HostedModelRequired,
            SttJobStage::Settings,
            false,
            "Choose a transcription model in Transcription > Hosted models.",
        )
    }
}

impl fmt::Display for SttJobError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for SttJobError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageContext {
    Automatic,
    Dynamic(Vec<String>),
    Fixed(String),
}

#[derive(Clone, Debug)]
pub struct FrozenJobSettings {
    pub(crate) voice_isolation: bool,
    /// The permitted model and its instructions when the recording started, or `None` while AI
    /// Correction was off. A later choice changes nothing for this recording.
    pub(crate) correction: Option<super::polish::Correction>,
    pub(crate) activity: super::local_engine::Activity,
    pub(crate) local: Option<Arc<super::local_engine::Engine>>,
    /// The saved local fallback when the recording started. Only a Hosted recording has one.
    pub(crate) fallback: Option<crate::storage::HostedFallback>,
    /// The Hosted model, or `None` when a Local engine transcribes.
    pub provider_id: Option<ProviderId>,
    /// Whether the live version of that model receives the recording while the user speaks.
    pub live: bool,
    /// The key that was saved when a recording sent in pieces started. No other key may carry it,
    /// and without one nothing of it is uploaded.
    pub(crate) saved_key: Option<super::credentials::polish::KeyRef>,
    pub language_context: LanguageContext,
    /// Recognition and History evidence, independent of Polish preferences.
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub keyterms: Vec<String>,
    pub options: crate::providers::RequestOptions,
    pub paste_after_transcription: bool,
    pub restore_clipboard: bool,
    /// Frozen from the Debug log setting; lets the provider layer write level records.
    pub diagnostics: bool,
    /// Shared by everything that still belongs to this recording, whichever engine runs it.
    pub(crate) usage: usage::RecordingUsage,
}

impl FrozenJobSettings {
    /// The provider this job may upload to. A Local job has none.
    pub(crate) fn hosted_provider(&self) -> Result<ProviderId, SttJobError> {
        self.provider_id
            .filter(|_| self.local.is_none())
            .ok_or_else(SttJobError::invalid)
    }

    /// A Hosted job with a saved local fallback sends each piece once and repeats nothing.
    pub(crate) fn has_fallback(&self) -> bool {
        self.fallback.is_some() && self.local.is_none()
    }

    fn model(&self) -> &'static str {
        match (&self.local, self.provider_id) {
            (Some(engine), _) => engine.model(),
            (None, Some(provider)) => match provider {
                ProviderId::ElevenLabsScribeV3 if self.live => live_providers::scribe::MODEL,
                ProviderId::DeepgramNova3 if self.live => live_providers::deepgram::MODEL,
                provider => provider.model(),
            },
            (None, None) => "",
        }
    }

    fn local_correction(&self) -> Option<super::polish::Local> {
        self.correction.as_ref()?.local()
    }

    fn for_recognition(&self) -> Self {
        Self {
            correction: None,
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug)]
pub struct JobRequest {
    pub owner: String,
    pub artifact_id: String,
    pub session_id: String,
    pub intent_id: String,
    pub artifact_intent_id: String,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct ActiveJob {
    pub job_sequence: u64,
    pub request: JobRequest,
    pub settings: FrozenJobSettings,
}

async fn local_run(
    engine: &super::local_engine::Engine,
    audio: Arc<[u8]>,
    gate: DispatchGate,
    usage: &usage::RecordingUsage,
    purpose: UsagePurpose,
) -> Result<TranscriptionResult, SttJobError> {
    // Engine::transcribe checks admission before enqueue, the worker checks again
    // before writing PCM and then checks liveness when returning its reply.
    // Once dispatched, preserve the reply across a pause. Cancellation still
    // stops the engine and fences result acceptance in SegmentState.
    let queued = std::sync::atomic::AtomicBool::new(false);
    let sent = std::sync::atomic::AtomicBool::new(false);
    let transcript = engine
        .transcribe(
            audio,
            Arc::new(move || {
                use std::sync::atomic::Ordering;
                if sent.load(Ordering::Acquire) {
                    return true;
                }
                if !gate() {
                    return false;
                }
                if queued.swap(true, Ordering::AcqRel) {
                    sent.store(true, Ordering::Release);
                }
                true
            }),
            usage.clone(),
            purpose,
        )
        .await?;
    Ok(TranscriptionResult {
        transcript,
        provider_id: None,
        provider_model: engine.model(),
        provider_ms: 0,
        edges: None,
    })
}

const fn no_speech() -> SttJobError {
    SttJobError::new(
        SttJobErrorCode::InvalidAudio,
        SttJobStage::Provider,
        true,
        "The recording contained no confident speech.",
    )
}

pub(crate) const TRANSCRIPTION_GAP: &str = "[Transcription gap]";
const MAX_SEGMENTS: usize = crate::audio::MAXIMUM_SEGMENTS;
const MAX_SEAM_REPAIRS: usize = 3;
const REPAIR_DURATION_LIMIT_MS: u64 = 60_000;

type ProviderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + 'a>>;
/// The key of a live dictation. It is read once.
pub(crate) type KeyFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<Arc<super::credentials::polish::ResolvedKey>, SttJobError>>
            + Send
            + 'a,
    >,
>;
pub(crate) type DispatchGate = Arc<dyn Fn() -> bool + Send + Sync>;
pub(crate) type SegmentPublisher = Arc<dyn Fn(PartialTranscriptEvent) + Send + Sync>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialTranscriptEvent {
    pub session_id: String,
    pub job_sequence: u64,
    pub dictation_id: String,
    pub ordinal: u32,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_correct: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrections: Option<Corrections>,
    /// Present for full snapshots. Offsets are half-open UTF-16 ranges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_words: Option<Vec<std::ops::Range<usize>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<PartialTranscriptStatus>,
    /// Present while a hosted model may correct the drafts of this recording. `text` is then all of
    /// the text, and nothing else of that recording is a delta.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftTag>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PartialTranscriptStatus {
    Retrying,
    Gap,
    Recovered,
}

#[derive(Clone, Debug)]
pub(crate) struct DictationCompletion {
    pub edit: Option<super::polish::Edit>,
    pub correction_notice: Option<super::polish::Notice>,
    pub corrections: Choices,
    pub gap_ranges: Vec<std::ops::Range<usize>>,
    pub provider: TranscriptionResult,
    pub partial: bool,
    pub credential_rejected: bool,
    /// The key the provider last accepted for this recording. Local models have none.
    pub credential: Option<super::credentials::polish::KeyRef>,
    pub has_speech: bool,
    pub stop_to_transcript_ms: u128,
}

pub(crate) trait SegmentProvider: Send + Sync {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: DispatchGate,
    ) -> ProviderFuture<'_>;

    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: DispatchGate,
    ) -> ProviderFuture<'_>;

    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        audio: NativeAudioArtifact,
        can_dispatch: DispatchGate,
    ) -> ProviderFuture<'_>;

    /// The key behind the last accepted request.
    fn accepted_key(&self) -> Option<super::credentials::polish::KeyRef> {
        None
    }

    /// Whether the key behind the replies so far is still the saved one.
    fn key_is_current(&self) -> bool {
        true
    }

    /// Whether any request of this recording has started. A provider that does not say counts as one
    /// that has.
    fn has_sent(&self) -> bool {
        true
    }

    /// The local fallback took over. The key is dropped, and no request may read another.
    fn retire(&self) {}

    /// Reads the key of a live dictation, which has no other request. `saved` is the key that Echo
    /// knew as the saved one when the recording started. If Echo has seen it change since, nothing
    /// is read. If the read itself shows a change, the key it found is not returned. Echo cannot
    /// see that another program replaced a key it had not read since its own start.
    fn live_key(
        &self,
        _settings: FrozenJobSettings,
        _saved: Option<super::credentials::polish::KeyRef>,
    ) -> KeyFuture<'_> {
        Box::pin(async { Err(SttJobError::invalid()) })
    }

    /// The provider refused the key during a live dictation.
    fn refuse_key(&self, _key: super::credentials::polish::KeyRef) {}

    /// What the user is told about a live dictation that ended with `code`.
    fn live_error(&self, code: SttJobErrorCode) -> SttJobError {
        SttJobError::new(
            code,
            SttJobStage::Provider,
            false,
            "The transcription provider failed.",
        )
    }
}

pub(crate) type StartJob = Arc<dyn Fn(&JobRequest) -> Result<ActiveJob, SttJobError> + Send + Sync>;

struct PairRepair {
    pending: bool,
    result: Option<Arc<TranscriptionResult>>,
}

struct SegmentState {
    /// Present when this dictation is sent while the user speaks.
    stream: Option<live::Stream>,
    live: incremental::Live,
    drafts: hosted_drafts::Regular,
    /// What the release may use in place of a request of its own.
    accepted: Option<hosted_drafts::Accepted>,
    preview: Transcript,
    published: Published,
    release_base: Option<Published>,
    audio: Option<NativeAudioArtifact>,
    duration_ms: u64,
    repairs: BTreeMap<u32, PairRepair>,
    repair_tasks: usize,
    repairs_closed: bool,
    seen: usize,
    pending: usize,
    suspended: bool,
    interrupted: bool,
    sealed: bool,
    finishing: bool,
    canceled: bool,
    job: Option<ActiveJob>,
    error: Option<SttJobError>,
    failures: BTreeSet<u32>,
    /// Wall time spent in provider requests, summed over pieces, retries and fallback.
    /// A successful attempt adds the provider's own request timer; a failed or quiet
    /// attempt adds the time measured around the call, so it includes call overhead.
    provider_ms: u128,
    credential_rejected: bool,
    results: BTreeMap<u32, Arc<TranscriptionResult>>,
    next_published_ordinal: u32,
    silent_ordinals: BTreeSet<u32>,
    dispatchers: Vec<std::task::Waker>,
    /// Set once, when the local model replaces the provider. No provider request starts or
    /// counts after it.
    fallback: Option<fallback::Start>,
}

/// One capture's provider work. Only release may consume its final result.
pub(crate) struct SegmentedDictation {
    pub(crate) polish_diagnostics: std::sync::OnceLock<super::polish::Diagnostics>,
    pub(crate) polish_markers: std::sync::OnceLock<super::credentials::polish::Markers>,
    pub(crate) fallback: std::sync::OnceLock<fallback::Fallback>,
    replacements: std::sync::OnceLock<Arc<Matcher>>,
    resumed_engine: std::sync::OnceLock<Arc<super::local_engine::Engine>>,
    request: JobRequest,
    jobs: TranscriptionJobs,
    provider: Arc<dyn SegmentProvider>,
    start_job: StartJob,
    publish_segment: SegmentPublisher,
    state: Mutex<SegmentState>,
    changed: tauri::async_runtime::Sender<()>,
    changes: tauri::async_runtime::Mutex<tauri::async_runtime::Receiver<()>>,
    #[cfg(test)]
    pub(crate) preview_hold: Mutex<Option<PreviewHold>>,
}

/// Keeps the next preview task from running until a test lets it go. The task drops the sender
/// it is given when it ends.
#[cfg(test)]
pub(crate) type PreviewHold = tokio::sync::oneshot::Receiver<tokio::sync::oneshot::Sender<()>>;

impl SegmentedDictation {
    #[cfg(test)]
    pub(crate) fn new(
        request: JobRequest,
        jobs: TranscriptionJobs,
        provider: Arc<dyn SegmentProvider>,
        start_job: StartJob,
    ) -> Arc<Self> {
        Self::new_with_publisher(request, jobs, provider, start_job, Arc::new(|_| {}))
    }

    pub(crate) fn new_with_publisher(
        request: JobRequest,
        jobs: TranscriptionJobs,
        provider: Arc<dyn SegmentProvider>,
        start_job: StartJob,
        publish_segment: SegmentPublisher,
    ) -> Arc<Self> {
        let (changed, changes) = tauri::async_runtime::channel(1);
        Arc::new(Self {
            polish_diagnostics: Default::default(),
            polish_markers: Default::default(),
            fallback: Default::default(),
            replacements: Default::default(),
            resumed_engine: Default::default(),
            request,
            jobs,
            provider,
            start_job,
            publish_segment,
            state: Mutex::new(SegmentState {
                stream: None,
                live: Default::default(),
                drafts: Default::default(),
                accepted: None,
                preview: Transcript::default(),
                published: Default::default(),
                release_base: None,
                audio: None,
                duration_ms: 0,
                repairs: BTreeMap::new(),
                repair_tasks: 0,
                repairs_closed: false,
                seen: 0,
                pending: 0,
                suspended: false,
                interrupted: false,
                sealed: false,
                finishing: false,
                canceled: false,
                job: None,
                error: None,
                failures: BTreeSet::new(),
                provider_ms: 0,
                credential_rejected: false,
                results: BTreeMap::new(),
                next_published_ordinal: 0,
                silent_ordinals: BTreeSet::new(),
                dispatchers: Vec::new(),
                fallback: None,
            }),
            changed,
            changes: tauri::async_runtime::Mutex::new(changes),
            #[cfg(test)]
            preview_hold: Default::default(),
        })
    }

    pub(crate) fn bind_replacements(&self, matcher: Arc<Matcher>) {
        self.replacements.get_or_init(|| matcher);
    }

    pub(crate) fn submit(self: &Arc<Self>, audio: &NativeAudioArtifact) -> Result<(), SttJobError> {
        self.validate_audio(audio)?;
        let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
        if state.canceled {
            return Err(job_canceled());
        }
        if state.suspended || state.sealed {
            return Ok(());
        }
        state.duration_ms = state.duration_ms.max(audio.metadata.duration_ms);
        if state.duration_ms >= REPAIR_DURATION_LIMIT_MS {
            Self::retire_repairs(&mut state, None);
        }
        if state.error.is_some() {
            state.sealed = audio.is_complete;
            return Ok(());
        }
        if let Some(stream) = &state.stream {
            // The provider hears it another way. What is kept here is for the local model, which
            // gets the whole recording or nothing.
            if state.fallback.is_some() && stream.lost_audio() {
                stream.end_capture();
                state.error = Some(self.provider.live_error(SttJobErrorCode::InvalidAudio));
                state.accepted = None;
                state.sealed = audio.is_complete;
                return Ok(());
            }
            state.seen = audio.segments.len();
            state.audio = Some(audio.clone());
            state.sealed = audio.is_complete;
            let _ = self.changed.try_send(());
            return Ok(());
        }
        if audio.is_complete && state.job.is_none() {
            match (self.start_job)(&self.request) {
                Ok(job) => state.job = Some(job),
                Err(error) => {
                    state.error = Some(error);
                    state.accepted = None;
                    Self::wake_dispatchers(&mut state);
                    state.sealed = true;
                    return Ok(());
                }
            }
        }
        // A delayed capture snapshot may precede one that already included its pieces.
        if audio.segments.len() < state.seen {
            return Ok(());
        }
        for segment in &audio.segments[state.seen..] {
            if state.fallback.is_some() {
                // The local run reads the kept pieces when the recording is complete.
                break;
            }
            if let Some(bytes) = &segment.bytes {
                state.pending += 1;
                let run = Arc::clone(self);
                let bytes = Arc::clone(bytes);
                let ordinal = segment.ordinal;
                tauri::async_runtime::spawn(async move {
                    run.transcribe(ordinal, bytes).await;
                });
            } else {
                state.silent_ordinals.insert(segment.ordinal);
                state.withdraw_draft(segment.ordinal);
            }
        }
        state.speak(None);
        state.audio = Some(audio.clone());
        state.seen = audio.segments.len();
        if audio.is_complete {
            state.live.seal();
            state.release_base = Some(state.published.clone());
        }
        state.sealed = audio.is_complete;
        self.schedule_repairs(&mut state);
        let _ = self.changed.try_send(());
        Ok(())
    }

    fn validate_audio(&self, audio: &NativeAudioArtifact) -> Result<(), SttJobError> {
        if audio.metadata.artifact_id != self.request.artifact_id
            || audio.metadata.session_id != self.request.session_id
            || audio.metadata.intent_id != self.request.artifact_intent_id
            || audio.segments.len() > MAX_SEGMENTS
            || audio
                .segments
                .iter()
                .enumerate()
                .any(|(index, piece)| piece.ordinal as usize != index)
        {
            return Err(SttJobError::invalid());
        }
        Ok(())
    }

    pub(crate) fn interrupt(&self) {
        let mut state = self.state.lock().expect("dictation state lock");
        state.suspended = true;
        state.interrupted = true;
        state.accepted = None;
        state.live.seal();
        Self::wake_dispatchers(&mut state);
    }

    pub(crate) fn resume(&self, reset: Option<&Arc<super::local_engine::Engine>>) {
        if let Some(engine) = reset {
            let _ = self.resumed_engine.set(engine.restart());
        }
        let mut state = self.state.lock().expect("dictation state lock");
        state.suspended = false;
        Self::wake_dispatchers(&mut state);
    }

    // A permit waiting on capacity must not dispatch during the decision.
    // Credential lookup and Local's worker queue can also outlive this check.
    fn dispatch_gate(
        self: &Arc<Self>,
        job: &ActiveJob,
        repair: Option<u32>,
    ) -> (DispatchGate, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let run = self.clone();
        let job = job.clone();
        let deferred = Arc::new(AtomicBool::new(false));
        let blocked = deferred.clone();
        let gate = Arc::new(move || {
            let state = run.state.lock().expect("dictation state lock");
            if !Self::accepts_dispatch(&state)
                || repair.is_some_and(|i| !Self::accepts_repair(&state, i))
                || run.jobs.is_cancelled(&job).unwrap_or(true)
            {
                return false;
            }
            if state.suspended {
                blocked.store(true, Ordering::Release);
                return false;
            }
            true
        });
        (gate, deferred)
    }

    async fn transcribe(self: &Arc<Self>, ordinal: u32, bytes: Arc<[u8]>) {
        let Some(permit) = self.wait_for_capacity(|| self.jobs.provider_permit()).await else {
            let mut state = self.state.lock().expect("dictation state lock");
            state.pending -= 1;
            self.cleanup_canceled(&state);
            let _ = self.changed.try_send(());
            return;
        };
        let (job, settings) = {
            let mut state = self.state.lock().expect("dictation state lock");
            if !Self::accepts_dispatch(&state) {
                state.pending -= 1;
                self.cleanup_canceled(&state);
                let _ = self.changed.try_send(());
                return;
            }
            if state.job.is_none() {
                match (self.start_job)(&self.request) {
                    Ok(job) => self.start_drafts(&mut state, job),
                    Err(error) => {
                        state.error = Some(error);
                        state.accepted = None;
                        Self::wake_dispatchers(&mut state);
                        state.pending -= 1;
                        let _ = self.changed.try_send(());
                        return;
                    }
                }
            }
            let job = state.job.clone().expect("first dispatch admitted the job");
            let settings = job.settings.for_recognition();
            (job, settings)
        };
        if self.jobs.is_cancelled(&job).unwrap_or(true) {
            self.cancel();
            let mut state = self.state.lock().expect("dictation state lock");
            state.pending -= 1;
            self.cleanup_canceled(&state);
            return;
        }
        let mut permit = Some(permit);
        let mut result = None;
        let mut retried = false;
        let mut attempt = 0;
        while attempt < 2 {
            let _permit = match permit.take() {
                Some(p) => p,
                None => match self.wait_for_capacity(|| self.jobs.provider_permit()).await {
                    Some(p) => p,
                    None => break,
                },
            };
            let (gate, deferred) = self.dispatch_gate(&job, None);
            let started = Instant::now();
            if !gate() {
                if deferred.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }
                break;
            }
            let outcome = match self.resumed_engine.get().or(settings.local.as_ref()) {
                Some(engine) => {
                    let (usage, purpose) = (&settings.usage, UsagePurpose::Segment);
                    local_run(engine, bytes.clone(), gate, usage, purpose).await
                }
                None => {
                    let request = self
                        .provider
                        .transcribe(settings.clone(), bytes.clone(), gate);
                    let Some(outcome) = self.until_fallback(request).await else {
                        break;
                    };
                    outcome
                }
            };
            // A denied preflight did not send audio or consume a retry.
            if outcome.is_err() && deferred.load(std::sync::atomic::Ordering::Acquire) {
                continue;
            }
            retried = attempt == 1;
            result = Some(outcome);
            {
                let mut state = self.state.lock().expect("dictation state lock");
                if settings.has_fallback() && self.replace_provider(&job, &mut state, &result) {
                    break;
                }
                // Failed and quiet attempts report no provider timer; count the call's wall time.
                state.provider_ms += match &result {
                    Some(Ok(result)) => result.provider_ms,
                    _ => started.elapsed().as_millis(),
                };
            }
            match &result {
                Some(Err(error))
                    if matches!(
                        error.code,
                        SttJobErrorCode::ProviderSilence | SttJobErrorCode::ProviderEmptyTranscript
                    ) =>
                {
                    result = Some(Ok(TranscriptionResult {
                        transcript: String::new(),
                        provider_id: settings.hosted_provider().ok(),
                        provider_model: settings.model(),
                        provider_ms: 0,
                        edges: None,
                    }));
                    break;
                }
                Some(Err(error)) if error.code == SttJobErrorCode::JobCanceled => break,
                Some(Err(error)) if attempt == 0 && error.retryable && !settings.has_fallback() => {
                    let state = self.state.lock().expect("dictation state lock");
                    attempt += 1;
                    if !state.interrupted
                        && Self::accepts_chunk(&state)
                        && !self.jobs.is_cancelled(&job).unwrap_or(true)
                    {
                        self.publish_status(
                            &job,
                            &state,
                            ordinal,
                            PartialTranscriptStatus::Retrying,
                        );
                    }
                }
                _ => break,
            }
        }
        {
            let mut state = self.state.lock().expect("dictation state lock");
            state.pending -= 1;
            if state.canceled || self.jobs.is_cancelled(&job).unwrap_or(true) {
                state.canceled = true;
                state.accepted = None;
                state.results.clear();
                Self::wake_dispatchers(&mut state);
            } else if Self::accepts_dispatch(&state) {
                match result {
                    Some(Ok(result)) => {
                        if retried && !state.interrupted {
                            self.publish_status(
                                &job,
                                &state,
                                ordinal,
                                PartialTranscriptStatus::Recovered,
                            );
                        }
                        state.results.insert(ordinal, Arc::new(result));
                        state.withdraw_draft(ordinal);
                        self.publish_contiguous_results(&job, &mut state)
                    }
                    Some(Err(error)) => {
                        // Whatever follows, no draft was the whole text.
                        state.accepted = None;
                        if error.code == SttJobErrorCode::JobCanceled {
                            state.canceled = true;
                            Self::wake_dispatchers(&mut state);
                        } else if settings.local.is_some() || self.never_had_a_key(&error) {
                            state.error = Some(error);
                            state.results.clear();
                            Self::wake_dispatchers(&mut state);
                        } else {
                            state.credential_rejected |= matches!(
                                error.code,
                                SttJobErrorCode::MissingProviderKey
                                    | SttJobErrorCode::ProviderCredentialRejected
                            );
                            state.failures.insert(ordinal);
                            state.withdraw_draft(ordinal);
                            if !state.interrupted {
                                self.publish_status(
                                    &job,
                                    &state,
                                    ordinal,
                                    PartialTranscriptStatus::Gap,
                                );
                            }
                            self.publish_contiguous_results(&job, &mut state)
                        }
                    }
                    None => {}
                }
            }
            self.schedule_repairs(&mut state);
            self.cleanup_canceled(&state);
            let _ = self.changed.try_send(());
        }
    }

    /// Whether `error` says that this recording has no key and nothing of it was sent. No request
    /// can follow then, so it ends with that error and not with a gap.
    fn never_had_a_key(&self, error: &SttJobError) -> bool {
        error.code == SttJobErrorCode::MissingProviderKey
            && error.stage == SttJobStage::Credential
            && !self.provider.has_sent()
    }

    fn publish_status(
        &self,
        job: &ActiveJob,
        state: &SegmentState,
        ordinal: u32,
        status: PartialTranscriptStatus,
    ) {
        let event = PartialTranscriptEvent {
            session_id: self.request.session_id.clone(),
            job_sequence: job.job_sequence,
            dictation_id: self.request.intent_id.clone(),
            ordinal,
            text: String::new(),
            status: Some(status),
            changed_words: None,
            corrections: None,
            can_correct: None,
            draft: None,
        };
        match &state.drafts.preview {
            Some(preview) => preview.note(event),
            None => (self.jobs).publish_if_live(job, || (self.publish_segment)(event)),
        }
    }

    fn active_matcher(&self) -> Option<&Matcher> {
        self.replacements
            .get()
            .map(Arc::as_ref)
            .filter(|matcher| matcher.enabled())
    }

    fn publish_contiguous_results(self: &Arc<Self>, job: &ActiveJob, state: &mut SegmentState) {
        if state.interrupted {
            return;
        }
        if let Some(local) = job.settings.local_correction() {
            self.notify_local(job, state, local);
            return;
        }
        // With drafts every event is the whole text, also when there are no Replacements.
        let preview = state.drafts.preview.clone();
        let matcher = match &preview {
            Some(_) => self.replacements.get().map(Arc::as_ref),
            None => self.active_matcher(),
        };
        let mut speech = None;
        loop {
            let ordinal = state.next_published_ordinal;
            let chunk = if state.failures.contains(&ordinal) {
                None
            } else if state.silent_ordinals.contains(&ordinal) {
                state.next_published_ordinal += 1;
                continue;
            } else if let Some(result) = state.results.get(&ordinal) {
                Some(result.transcript.as_str())
            } else {
                break;
            };
            state.next_published_ordinal += 1;
            let ordinal = preview
                .as_ref()
                .map_or(ordinal, |preview| preview.next_ordinal());
            // A piece without words adds none, however long it is. Beyond a limit it would take the
            // text before it away.
            let is_empty = chunk.is_some_and(|chunk| strip_edge_ellipses(chunk).is_empty());
            if preview.is_some() && is_empty {
                continue;
            }
            let mut corrections = None;
            let (text, changed_words) = if let Some(matcher) = matcher {
                let Some((text, ranges)) = state.preview.publish(
                    matcher,
                    chunk,
                    ordinal,
                    &mut state.published,
                    &mut corrections,
                ) else {
                    // With drafts, a piece that ends up here was too long to show.
                    state.drafts.lacks_piece = true;
                    continue;
                };
                (text, Some(ranges))
            } else if let Some(chunk) = chunk {
                let start = state
                    .failures
                    .range(..ordinal)
                    .next_back()
                    .map_or(0, |gap| gap + 1);
                let previous = stitch(
                    state
                        .results
                        .range(start..ordinal)
                        .map(|(_, result)| result.as_ref()),
                );
                (clean_seam(&previous, chunk), None)
            } else {
                (TRANSCRIPTION_GAP.to_string(), None)
            };
            if !text.is_empty() {
                if matcher.is_none() && job.settings.correction.is_some() {
                    state.published.append(ordinal, &text);
                }
                let event = PartialTranscriptEvent {
                    session_id: self.request.session_id.clone(),
                    job_sequence: job.job_sequence,
                    dictation_id: self.request.intent_id.clone(),
                    ordinal,
                    text,
                    changed_words,
                    corrections,
                    can_correct: Some(matcher.is_some() || job.settings.correction.is_some()),
                    status: None,
                    draft: None,
                };
                if preview.is_some() {
                    speech = Some(event);
                } else {
                    self.jobs
                        .publish_if_live(job, || (self.publish_segment)(event));
                }
            }
        }
        state.speak(speech);
    }

    async fn wait_for_capacity<F: Future>(&self, acquire: impl Fn() -> F) -> Option<F::Output> {
        let mut capacity = None;
        std::future::poll_fn(|context| {
            let mut state = self.state.lock().expect("dictation state lock");
            if !Self::accepts_dispatch(&state) {
                return std::task::Poll::Ready(None);
            }
            if state.suspended {
                // Drop the queued receiver lock and any acquired repair slot.
                // Other recordings must be able to use both while we wait.
                capacity = None;
                Self::register_dispatcher(&mut state, context.waker());
                return std::task::Poll::Pending;
            }
            match capacity
                .get_or_insert_with(|| Box::pin(acquire()))
                .as_mut()
                .poll(context)
            {
                std::task::Poll::Ready(permit) => std::task::Poll::Ready(Some(permit)),
                std::task::Poll::Pending => {
                    Self::register_dispatcher(&mut state, context.waker());
                    std::task::Poll::Pending
                }
            }
        })
        .await
    }

    fn accepts_chunk(state: &SegmentState) -> bool {
        !state.canceled && state.error.is_none()
    }

    fn accepts_dispatch(state: &SegmentState) -> bool {
        Self::accepts_chunk(state) && state.fallback.is_none()
    }

    fn register_dispatcher(state: &mut SegmentState, waker: &std::task::Waker) {
        if !state.dispatchers.iter().any(|saved| saved.will_wake(waker)) {
            state.dispatchers.push(waker.clone());
        }
    }

    fn wake_dispatchers(state: &mut SegmentState) {
        state.live.wake();
        for waker in state.dispatchers.drain(..) {
            waker.wake();
        }
    }

    fn cleanup_canceled(&self, state: &SegmentState) {
        if state.canceled && state.pending == 0 && state.repair_tasks == 0 {
            if let Some(job) = &state.job {
                let _ = self.jobs.complete_success(job);
            }
        }
    }

    pub(crate) fn fail(&self, error: SttJobError) {
        let mut state = self.state.lock().expect("dictation state lock");
        if state.error.is_none() && !state.canceled {
            state.error = Some(error);
            state.accepted = None;
            state.audio = None;
            state.results.clear();
            if let Some(stream) = &state.stream {
                stream.cancel();
            }
            Self::wake_dispatchers(&mut state);
        }
        let _ = self.changed.try_send(());
    }

    pub(crate) fn cancel(&self) {
        let mut state = self.state.lock().expect("dictation state lock");
        state.canceled = true;
        state.accepted = None;
        if let Some(stream) = &state.stream {
            stream.cancel();
        }
        if let Some(engine) = self.resumed_engine.get() {
            engine.stop();
        }
        state.audio = None;
        state.results.clear();
        Self::wake_dispatchers(&mut state);
        if let Some(job) = &state.job {
            if let Some(engine) = &job.settings.local {
                engine.stop();
            }
            let _ = self.jobs.cancel(
                &job.request.owner,
                &job.request.session_id,
                &job.request.intent_id,
            );
        }
        self.cleanup_canceled(&state);
        let _ = self.changed.try_send(());
    }

    pub(crate) fn job(&self) -> Option<ActiveJob> {
        self.state.lock().ok()?.job.clone()
    }

    /// Failed short dictations retain their stitch if strict whole-audio recovery fails.
    pub(crate) async fn release(
        self: &Arc<Self>,
        audio: &NativeAudioArtifact,
    ) -> Result<(ActiveJob, DictationCompletion), SttJobError> {
        if !audio.is_complete {
            return Err(SttJobError::invalid());
        }
        self.submit(audio)?;
        let (mut job, mut completion, mut spans) = match self.finish_with_spans().await {
            Err(error) if error.code == SttJobErrorCode::InvalidAudio => {
                // A silent recording can have zero RUNs. Reset its session
                // even though it has no transcript to persist or deliver.
                if let Some(engine) = self
                    .resumed_engine
                    .get()
                    .cloned()
                    .or_else(|| self.job().and_then(|job| job.settings.local))
                    .filter(|_| !self.fell_back())
                {
                    engine.finish().await?;
                }
                return Err(error);
            }
            result => result?,
        };
        if let Some(engine) = self.resumed_engine.get() {
            job.settings.local = Some(engine.clone());
        }
        if completion.partial
            && !job.settings.has_fallback()
            && audio.metadata.duration_ms < REPAIR_DURATION_LIMIT_MS
        {
            let (whole, provider_elapsed) = self
                .until_canceled(async {
                    let _permit = self.jobs.provider_permit().await;
                    let run = Arc::clone(self);
                    let dispatch_job = job.clone();
                    let can_dispatch: DispatchGate = Arc::new(move || {
                        let state = run.state.lock().expect("dictation state lock");
                        Self::accepts_chunk(&state)
                            && !run.jobs.is_cancelled(&dispatch_job).unwrap_or(true)
                    });
                    if !can_dispatch() {
                        return (Err(job_canceled()), 0);
                    }
                    let started = Instant::now();
                    let result = match &job.settings.local {
                        Some(engine) => {
                            let usage = &job.settings.usage;
                            let audio = audio.whole_wav();
                            local_run(engine, audio, can_dispatch, usage, UsagePurpose::Whole).await
                        }
                        None => {
                            self.provider
                                .transcribe_whole(
                                    job.settings.for_recognition(),
                                    audio.clone(),
                                    can_dispatch,
                                )
                                .await
                        }
                    };
                    (result, started.elapsed().as_millis())
                })
                .await?;
            let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            if self.jobs.is_cancelled(&job)? {
                return Err(job_canceled());
            }
            state.provider_ms += whole
                .as_ref()
                .map_or(provider_elapsed, |result| result.provider_ms);
            if let Err(error) = &whole {
                completion.credential_rejected |= matches!(
                    error.code,
                    SttJobErrorCode::MissingProviderKey
                        | SttJobErrorCode::ProviderCredentialRejected
                );
            }
            if let Ok(result) = whole {
                if !result.transcript.trim().is_empty() {
                    spans = vec![Span::whole(result.transcript.len())];
                    completion.provider = result;
                    completion.gap_ranges.clear();
                    completion.partial = false;
                    completion.credential_rejected = false;
                    completion.credential = self.provider.accepted_key();
                    completion.has_speech = true;
                    for ordinal in &state.failures {
                        self.publish_status(
                            &job,
                            &state,
                            *ordinal,
                            PartialTranscriptStatus::Recovered,
                        );
                    }
                }
            }
            completion.provider.provider_ms = state.provider_ms;
        }
        // The fallback has finished its own engine already.
        if let Some(engine) = job.settings.local.as_ref().filter(|_| !self.fell_back()) {
            engine.finish().await?;
        }
        if let Some(local) = job.settings.local_correction() {
            self.finish_local(&job, local, spans, &mut completion)
                .await?;
            completion.stop_to_transcript_ms = audio
                .stopped_at
                .map_or(0, |stop| stop.elapsed().as_millis());
            return Ok((job, completion));
        }
        let (published, drafts, accepted) = {
            let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            let published = state.release_base.take().unwrap_or_default();
            (published, state.drafts.leave(), state.accepted.take())
        };
        if let Some(turn) = drafts {
            // The stop ended them. A request of theirs still holds the model until it is dropped,
            // and the final text would find it taken. Whoever takes their results is not awaited.
            let _taken = self.until_canceled(turn.acquire()).await?;
            turn.close();
        }
        let protected = match self.active_matcher() {
            Some(matcher) => matcher.final_with_offsets(
                &mut completion.provider.transcript,
                &completion.gap_ranges,
                &published,
                &mut completion.corrections.original,
            ),
            None => Some(Vec::new()),
        };
        {
            use super::polish::{Evaluation, Skip};
            let correction = job.settings.correction.as_ref();
            let mut evaluation = Evaluation::new(
                correction.map(|correction| correction.ready.as_ref()),
                self.polish_diagnostics
                    .get()
                    .filter(|_| job.settings.diagnostics),
            );
            if !completion.has_speech {
                evaluation.skip(Skip::MissingSpeech);
            } else if completion.partial {
                evaluation.skip(Skip::Partial);
            } else if !completion.gap_ranges.is_empty() {
                evaluation.skip(Skip::Gaps);
            } else if correction.is_none() {
                evaluation.skip(Skip::Inactive);
            } else if let (Some(correction), Some(writes)) = (correction, protected) {
                let fence = |check: &dyn Fn() -> bool| {
                    let Ok(state) = self.state.lock() else {
                        return false;
                    };
                    Self::accepts_chunk(&state) && self.jobs.polish_if_live(&job, check)
                };
                let mut canceled = self.jobs.watch_polish(&job).inspect_err(|error| {
                    if error.code != SttJobErrorCode::JobCanceled {
                        evaluation.watch_failed();
                    }
                })?;
                self.still_finishes(&job, &mut canceled)?;
                let text = &completion.provider.transcript;
                if let Some(accepted) = accepted.filter(|last| last.answers(&job, text, &writes)) {
                    completion.edit = accepted.edit;
                    evaluation.reuse(completion.edit.is_some());
                } else {
                    evaluation.measure(&job.settings.usage);
                    let mut pass = std::pin::pin!(correction.ready.evaluate_for(
                        text,
                        writes,
                        super::polish::Language::for_job(&job.settings),
                        &correction.instructions,
                        super::polish::Dispatch {
                            markers: self.polish_markers.get().cloned(),
                            fence: &fence,
                        },
                        &mut evaluation,
                    ));
                    completion.edit = self
                        .until_canceled(std::future::poll_fn(|cx| {
                            if std::pin::Pin::new(&mut canceled).poll(cx).is_ready() {
                                return std::task::Poll::Ready(Err(job_canceled()));
                            }
                            pass.as_mut().poll(cx).map(Ok)
                        }))
                        .await??;
                }
                // The last poll may have ended the job itself.
                self.still_finishes(&job, &mut canceled)?;
                let is_changed = completion.edit.is_some();
                let activation = correction.ready.activation();
                completion.corrections.hosted = activation
                    .filter(|_| is_changed || evaluation.unchanged())
                    .map(|activation| HostedAnswer {
                        activation,
                        is_changed,
                    });
            } else {
                evaluation.skip(Skip::ProtectionUnavailable);
            }
            completion.correction_notice = evaluation.notice();
        }
        if let Some(edit) = &completion.edit {
            completion.corrections.polished = published.compose(
                &completion.provider.transcript,
                edit.text(),
                completion.corrections.original.as_ref(),
            );
        }
        completion.stop_to_transcript_ms = audio
            .stopped_at
            .map_or(0, |stop| stop.elapsed().as_millis());
        Ok((job, completion))
    }

    fn schedule_repairs(self: &Arc<Self>, state: &mut SegmentState) {
        if state.suspended
            || state.repairs_closed
            || state.duration_ms >= REPAIR_DURATION_LIMIT_MS
            || state.repairs.len() >= MAX_SEAM_REPAIRS
            || !Self::accepts_dispatch(state)
            || (state.job.as_ref()).is_some_and(|job| job.settings.has_fallback())
        {
            return;
        }
        let Some(audio) = &state.audio else {
            return;
        };
        for pair in audio.segments.windows(2) {
            if state.repairs.len() >= MAX_SEAM_REPAIRS {
                break;
            }
            let left = pair[0].ordinal;
            if state.repairs.contains_key(&left) {
                continue;
            }
            let (Some(first), Some(second)) =
                (state.results.get(&left), state.results.get(&(left + 1)))
            else {
                continue;
            };
            if strip_edge_ellipses(&first.transcript).is_empty()
                || strip_edge_ellipses(&second.transcript).is_empty()
            {
                continue;
            }
            let missing_or_uncertain_edges = first
                .provider_id
                .is_some_and(|id| id.reports_edge_confidence())
                && (!first
                    .edges
                    .and_then(|edges| edges.last)
                    .is_some_and(|edge| edge.confident())
                    || !second
                        .edges
                        .and_then(|edges| edges.first)
                        .is_some_and(|edge| edge.confident()));
            if pair[0].cut_kind != SegmentCutKind::Valley && !missing_or_uncertain_edges {
                continue;
            }
            let Some(bytes) = audio.pair_wav(left) else {
                continue;
            };
            let Some(job) = state.job.clone() else {
                continue;
            };
            state.repairs.insert(
                left,
                PairRepair {
                    pending: true,
                    result: None,
                },
            );
            state.repair_tasks += 1;
            let run = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                run.repair(left, bytes, job).await;
            });
        }
    }

    fn accepts_repair(state: &SegmentState, left: u32) -> bool {
        !state.canceled
            && state.error.is_none()
            && state.duration_ms < REPAIR_DURATION_LIMIT_MS
            && state
                .repairs
                .get(&left)
                .is_some_and(|repair| repair.pending)
    }

    async fn while_repair_pending<T>(
        &self,
        left: u32,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        let mut future = Box::pin(future);
        std::future::poll_fn(|context| {
            let mut state = self.state.lock().expect("dictation state lock");
            if !Self::accepts_repair(&state, left) {
                return std::task::Poll::Ready(None);
            }
            Self::register_dispatcher(&mut state, context.waker());
            drop(state);
            future.as_mut().poll(context).map(Some)
        })
        .await
    }

    async fn repair(self: Arc<Self>, left: u32, bytes: Arc<[u8]>, job: ActiveJob) {
        let result = self
            .while_repair_pending(left, async {
                loop {
                    let Some(_permits) = self
                        .wait_for_capacity(|| async {
                            let slot = self.jobs.repair_slot().await;
                            (slot, self.jobs.provider_permit().await)
                        })
                        .await
                    else {
                        return (Err(job_canceled()), 0);
                    };
                    let (gate, deferred) = self.dispatch_gate(&job, Some(left));
                    let started = Instant::now();
                    if !gate() {
                        if deferred.load(std::sync::atomic::Ordering::Acquire) {
                            continue;
                        }
                        return (Err(job_canceled()), 0);
                    }
                    let outcome = match self.resumed_engine.get().or(job.settings.local.as_ref()) {
                        Some(engine) => {
                            let (usage, purpose) = (&job.settings.usage, UsagePurpose::Repair);
                            local_run(engine, bytes.clone(), gate, usage, purpose).await
                        }
                        None => {
                            self.provider
                                .transcribe_pair(
                                    job.settings.for_recognition(),
                                    bytes.clone(),
                                    gate,
                                )
                                .await
                        }
                    };
                    if outcome.is_ok() || !deferred.load(std::sync::atomic::Ordering::Acquire) {
                        return (outcome, started.elapsed().as_millis());
                    }
                }
            })
            .await;
        let mut state = self.state.lock().expect("dictation state lock");
        if let Some((outcome, elapsed)) = &result {
            state.provider_ms += outcome
                .as_ref()
                .map_or(*elapsed, |result| result.provider_ms);
        }
        if Self::accepts_repair(&state, left) && !self.jobs.is_cancelled(&job).unwrap_or(true) {
            if let Some((Err(error), _)) = &result {
                if job.settings.local.is_some() {
                    state.error = Some(error.clone());
                    state.accepted = None;
                    Self::wake_dispatchers(&mut state);
                }
            }
            let repair = state.repairs.get_mut(&left).expect("reserved repair");
            repair.result = result
                .and_then(|(outcome, _)| outcome.ok())
                .filter(TranscriptionResult::usable_repair)
                .map(Arc::new);
            repair.pending = false;
        }
        state.repair_tasks -= 1;
        self.cleanup_canceled(&state);
        let _ = self.changed.try_send(());
    }

    fn retire_repairs(state: &mut SegmentState, keep: Option<u32>) {
        for (left, repair) in &mut state.repairs {
            if Some(*left) != keep {
                repair.pending = false;
            }
        }
        Self::wake_dispatchers(state);
    }

    /// Completed disjoint repairs consume two originals; earlier seams win.
    fn final_pieces(state: &SegmentState) -> Vec<Option<Piece>> {
        let mut pieces = Vec::new();
        let mut ordinal = 0;
        while ordinal < state.seen as u32 {
            let repair = if state.duration_ms < REPAIR_DURATION_LIMIT_MS {
                state
                    .repairs
                    .get(&ordinal)
                    .and_then(|repair| repair.result.as_ref())
            } else {
                None
            };
            if let Some(repair) = repair {
                pieces.push(Some(Piece {
                    origin: Origin::Repair(ordinal),
                    result: repair.clone(),
                    quiet: true,
                }));
                ordinal += 2;
            } else {
                if state.failures.contains(&ordinal) {
                    pieces.push(None);
                } else if let Some(original) = state.results.get(&ordinal) {
                    pieces.push(Some(Piece {
                        origin: Origin::Original(ordinal),
                        result: original.clone(),
                        quiet: true,
                    }));
                }
                ordinal += 1;
            }
        }
        pieces
    }

    fn final_seam(state: &SegmentState) -> Option<u32> {
        if state.duration_ms >= REPAIR_DURATION_LIMIT_MS {
            return None;
        }
        let final_left = state.results.iter().rev().find_map(|(&left, first)| {
            let second = state.results.get(&(left + 1))?;
            (!strip_edge_ellipses(&first.transcript).is_empty()
                && !strip_edge_ellipses(&second.transcript).is_empty())
            .then_some(left)
        })?;
        let mut ordinal = 0;
        while ordinal < final_left {
            ordinal += if state
                .repairs
                .get(&ordinal)
                .is_some_and(|repair| repair.result.is_some())
            {
                2
            } else {
                1
            };
        }
        (ordinal == final_left).then_some(final_left)
    }

    /// Whether the release of `job` may go on, asked anew. `canceled` is the watch of its correction.
    fn still_finishes(
        &self,
        job: &ActiveJob,
        canceled: &mut tokio::sync::oneshot::Receiver<()>,
    ) -> Result<(), SttJobError> {
        use tokio::sync::oneshot::error::TryRecvError;
        {
            let state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            if state.canceled {
                return Err(job_canceled());
            }
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
        }
        let is_watched = canceled.try_recv() == Err(TryRecvError::Empty);
        if !is_watched || self.jobs.is_cancelled(job)? {
            return Err(job_canceled());
        }
        Ok(())
    }

    async fn until_canceled<T>(&self, future: impl Future<Output = T>) -> Result<T, SttJobError> {
        let mut future = Box::pin(future);
        std::future::poll_fn(|context| {
            let mut state = self.state.lock().expect("dictation state lock");
            if state.canceled {
                return std::task::Poll::Ready(Err(job_canceled()));
            }
            if let Some(error) = &state.error {
                return std::task::Poll::Ready(Err(error.clone()));
            }
            Self::register_dispatcher(&mut state, context.waker());
            drop(state);
            future.as_mut().poll(context).map(Ok)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn finish(
        self: &Arc<Self>,
    ) -> Result<(ActiveJob, DictationCompletion), SttJobError> {
        self.finish_with_spans()
            .await
            .map(|(job, result, _)| (job, result))
    }

    async fn finish_with_spans(
        self: &Arc<Self>,
    ) -> Result<(ActiveJob, DictationCompletion, Vec<Span>), SttJobError> {
        {
            let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            if state.finishing {
                return Err(SttJobError::invalid());
            }
            state.finishing = true;
        }
        self.settle().await?;
        if self.fell_back() {
            return self.finish_with_fallback().await;
        }
        self.assemble()
    }

    /// Waits for the provider work that still counts, then for the last word on its key.
    async fn settle(self: &Arc<Self>) -> Result<(), SttJobError> {
        let mut changes = self.changes.lock().await;
        loop {
            {
                let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
                if state.canceled {
                    return Err(job_canceled());
                }
                if let Some(error) = &state.error {
                    return Err(error.clone());
                }
                if !state.sealed {
                    return Err(SttJobError::invalid());
                }
                if state.pending == 0 && !state.repairs_closed {
                    self.schedule_repairs(&mut state);
                    state.repairs_closed = true;
                    let keep = Self::final_seam(&state);
                    Self::retire_repairs(&mut state, keep);
                }
                if state.pending == 0 && state.repair_tasks == 0 {
                    self.check_final_key(&mut state);
                    return Ok(());
                }
            }
            changes.recv().await;
        }
    }

    fn assemble(&self) -> Result<(ActiveJob, DictationCompletion, Vec<Span>), SttJobError> {
        let state = self.state.lock().map_err(|_| SttJobError::invalid())?;
        if state.canceled {
            return Err(job_canceled());
        }
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        let job = state.job.clone().ok_or_else(SttJobError::invalid)?;
        let mut result = TranscriptionResult {
            transcript: String::new(),
            provider_id: job.settings.hosted_provider().ok(),
            provider_model: job.settings.model(),
            provider_ms: state.provider_ms,
            edges: None,
        };
        let fell_back = state.fallback.is_some();
        let stream = state.stream.as_ref().filter(|_| !fell_back);
        let heard = stream.map(|stream| stream.text().ok_or_else(SttJobError::invalid));
        let heard = heard.transpose()?;
        let pieces = Self::final_pieces(&state);
        let partial = !state.failures.is_empty();
        let credential_rejected = state.credential_rejected;
        let stopped = state.audio.as_ref().and_then(|audio| audio.stopped_at);
        drop(state);
        // Local text proves nothing about a key the provider accepted before it failed.
        let mut accepted = self.provider.accepted_key().filter(|_| !fell_back);
        let (mut text, spans) = match heard {
            Some((words, key)) => {
                accepted = key;
                let mut text = Transcript::default();
                text.append(&words, false);
                let spans = (!words.is_empty()).then(|| Span::whole(words.len()));
                (text, Vec::from_iter(spans))
            }
            None => stitching::assemble(pieces),
        };
        let has_speech = !spans.is_empty();
        if self.active_matcher().is_none() && job.settings.local_correction().is_none() {
            text.gaps.clear();
        }
        result.transcript = text.text;
        if result.transcript.is_empty() {
            return Err(no_speech());
        }
        Ok((
            job,
            DictationCompletion {
                edit: None,
                correction_notice: None,
                corrections: Default::default(),
                gap_ranges: text.gaps,
                provider: result,
                partial,
                credential_rejected,
                credential: accepted,
                has_speech,
                stop_to_transcript_ms: stopped.map_or(0, |stop| stop.elapsed().as_millis()),
            },
            spans,
        ))
    }
}
