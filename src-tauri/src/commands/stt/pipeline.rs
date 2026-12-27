use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::audio::{
    ArtifactReleaseDisposition, ArtifactReleaseRequest, DesktopAudioCapture, TrustedCaptureOwner,
};
use crate::providers::{self, TranscriptionRequest, TranscriptionResult};
use crate::services::credentials::polish::{KeyRef, ResolvedKey};
use crate::services::dictation::{
    replacements::Matcher, ActiveJob, DictationCompletion, DispatchGate, FrozenJobSettings,
    JobRequest, SttJobError, SttJobErrorCode,
};
use crate::services::runtime::{EchoErrorCode, EchoRuntime};
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::storage::UsagePurpose;

use super::errors::*;
use super::events::{emit_job, emit_state, JobEvent};
use super::persistence::{persist_success, SuccessfulTranscription};
use super::settings::resolve_key_at_start;
use super::TranscribeArtifactResult;

pub(super) type ProviderResult = Result<TranscriptionResult, providers::ProviderError>;

type RecordRefusal = Box<dyn Fn(KeyRef) + Send + Sync>;

/// Per-dictation API key cell. Holds no `Debug`, `Display` or `Serialize` impls so the key
/// cannot reach logs, errors or events, and drops when the dictation ends. It holds one key at most:
/// a dictation never goes on with another one.
#[derive(Default)]
pub(super) struct DictationCredential {
    kept: std::sync::Mutex<Option<Arc<ResolvedKey>>>,
    /// Held while the store is read, so requests that need the key together share one read.
    reading: tauri::async_runtime::Mutex<()>,
    accepted: std::sync::Mutex<Option<KeyRef>>,
    record_refusal: Option<RecordRefusal>,
    lifetime: std::sync::Mutex<Lifetime>,
    /// A local model transcribes the whole dictation if this key fails.
    yields_to_local: AtomicBool,
    /// Whether any request has started.
    sent: AtomicBool,
    /// Runs after a request was allowed and before it starts, so a test can hold it there.
    #[cfg(test)]
    pub(super) before_request: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Runs after a request found this cell open and before it uses the kept key or reads one.
    #[cfg(test)]
    pub(super) found_open: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// Whether a dictation may still read the store or start a request.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Lifetime {
    /// It may read one key, once, and use it for as long as that is the saved one.
    #[default]
    OneKey,
    /// The one read could not reach the store. Every request fails like that one.
    Unreadable,
    /// No more. Every request fails like one without a key.
    Closed,
}

impl DictationCredential {
    pub(super) fn recording(refusal: impl Fn(KeyRef) + Send + Sync + 'static) -> Self {
        Self {
            record_refusal: Some(Box::new(refusal)),
            ..Self::default()
        }
    }

    /// Drops every answer that is still open when the key fails, because the local model then
    /// transcribes the whole dictation. Without one, speech that was already sent counts.
    pub(super) fn yield_to_local(&self) {
        self.yields_to_local.store(true, Ordering::Release);
    }

    fn yields_to_local(&self) -> bool {
        self.yields_to_local.load(Ordering::Acquire)
    }

    /// Whether any request has started. After a request failed for want of a key, the answer
    /// never changes, because no request starts from then on.
    pub(super) fn has_sent(&self) -> bool {
        self.sent.load(Ordering::Acquire)
    }

    /// Records that the provider refused `key` during a live dictation.
    pub(super) fn refused(&self, key: KeyRef) {
        if let Some(record) = &self.record_refusal {
            record(key);
        }
    }

    /// Drops the key and reads no other.
    pub(super) fn retire(&self) {
        *self.lifetime.lock().expect("key lifetime lock") = Lifetime::Closed;
        self.kept.lock().expect("kept key lock").take();
    }

    /// Whether the kept key is still the saved one. Without a kept key nothing was answered.
    pub(super) fn is_current(&self) -> bool {
        let kept = self.kept.lock().expect("kept key lock").clone();
        kept.is_none_or(|key| key.is_current())
    }

    fn lifetime(&self) -> Lifetime {
        *self.lifetime.lock().expect("key lifetime lock")
    }

    pub(super) fn accepted(&self) -> Option<KeyRef> {
        *self.accepted.lock().expect("accepted key lock")
    }

    /// Runs one request with `key`, unless the key is no longer the saved one. When the provider
    /// refuses the key, permission to correct with it ends before this returns, so no recovery
    /// can run first. No later request starts then.
    pub(super) async fn send<F: Future<Output = ProviderResult>>(
        &self,
        key: Arc<ResolvedKey>,
        request: impl FnOnce(Arc<ResolvedKey>) -> F,
        failed: impl FnOnce(providers::ProviderError) -> SttJobError,
    ) -> Result<TranscriptionResult, SttJobError> {
        if !key.is_current() {
            self.drop_key(&key);
            return Err(missing_key());
        }
        #[cfg(test)]
        if let Some(hold) = self.before_request.get() {
            hold();
        }
        let answer = self.until_closed(&key, request(Arc::clone(&key))).await;
        let result = answer.ok_or_else(|| {
            self.drop_key(&key);
            missing_key()
        })?;
        match &result {
            Ok(_) if self.yields_to_local() && !key.is_current() => {
                self.drop_key(&key);
                return Err(missing_key());
            }
            Ok(_) => *self.accepted.lock().expect("accepted key lock") = Some(key.reference()),
            Err(error) if error.code == providers::ProviderErrorCode::CredentialRejected => {
                key.refuse(|refused| {
                    // Recording waits for the settings database. No request may take the key then.
                    self.drop_key(&key);
                    if let Some(record) = &self.record_refusal {
                        record(refused);
                    }
                });
                self.drop_key(&key);
            }
            Err(_) => {}
        }
        result.map_err(failed)
    }

    /// Starts `request` only while this cell is open. `retire` waits for the same lock, so once it
    /// has returned no request starts, and none goes further if a local model takes over. The
    /// request starts only if `key` is still the saved one. `is_current` reads that under the lock
    /// every refusal and change of the key takes, so one that came first sends nothing, and a later
    /// one meets a started request.
    async fn until_closed<T>(
        &self,
        key: &ResolvedKey,
        request: impl Future<Output = T>,
    ) -> Option<T> {
        let mut request = std::pin::pin!(request);
        let mut started = false;
        std::future::poll_fn(|context| {
            let lifetime = self.lifetime.lock().expect("key lifetime lock");
            let closed = *lifetime == Lifetime::Closed;
            let ends = if started {
                closed && self.yields_to_local()
            } else {
                closed || !key.is_current()
            };
            if ends {
                return std::task::Poll::Ready(None);
            }
            started = true;
            self.sent.store(true, Ordering::Release);
            request.as_mut().poll(context).map(Some)
        })
        .await
    }

    /// The key this dictation uses, read from the store once. A kept key that is no longer the
    /// saved one fails this request and every later one like a missing key.
    pub(super) async fn resolve_with<F, Fut>(
        &self,
        fetch: F,
    ) -> Result<Arc<ResolvedKey>, SttJobError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ResolvedKey, SttJobError>>,
    {
        let _reading = self.reading.lock().await;
        let kept = {
            // The cell closes before it drops its key. Seen under this lock, it is open without a
            // key only until its first read.
            let lifetime = self.lifetime.lock().expect("key lifetime lock");
            match *lifetime {
                Lifetime::OneKey => {}
                Lifetime::Unreadable => return Err(credential_unavailable()),
                Lifetime::Closed => return Err(missing_key()),
            }
            self.kept.lock().expect("kept key lock").clone()
        };
        #[cfg(test)]
        if let Some(hold) = self.found_open.get() {
            hold();
        }
        if let Some(key) = kept {
            if key.is_current() {
                return Ok(key);
            }
            self.drop_key(&key);
            return Err(missing_key());
        }
        let key = Arc::new(fetch().await.inspect_err(|error| {
            self.end(match error.code {
                SttJobErrorCode::CredentialUnavailable => Lifetime::Unreadable,
                _ => Lifetime::Closed,
            });
        })?);
        *self.kept.lock().expect("kept key lock") = Some(Arc::clone(&key));
        if self.lifetime() == Lifetime::Closed {
            // The fallback took over during the read.
            self.drop_key(&key);
            return Err(missing_key());
        }
        Ok(key)
    }

    fn end(&self, end: Lifetime) {
        let mut lifetime = self.lifetime.lock().expect("key lifetime lock");
        if *lifetime == Lifetime::OneKey {
            *lifetime = end;
        }
    }

    fn drop_key(&self, stale: &Arc<ResolvedKey>) {
        self.end(Lifetime::Closed);
        self.kept
            .lock()
            .expect("kept key lock")
            .take_if(|kept| Arc::ptr_eq(kept, stale));
    }
}

pub(super) async fn transcribe_strict_wav(
    app: &AppHandle<impl tauri::Runtime>,
    client: &reqwest::Client,
    credential: &DictationCredential,
    settings: FrozenJobSettings,
    request: (TranscriptionRequest, UsagePurpose),
    can_dispatch: DispatchGate,
) -> Result<TranscriptionResult, SttJobError> {
    let (request, purpose) = request;
    let usage = &settings.usage;
    let provider = settings.hosted_provider()?;
    transcribe_strict_wav_with(
        credential,
        can_dispatch,
        || resolve_key_at_start(app, settings.clone()),
        |api_key| async move {
            let (key, measured) = (api_key.as_str(), (usage, purpose));
            providers::transcribe_strict(client, provider, &request, key, measured).await
        },
    )
    .await
}

pub(super) async fn transcribe_strict_wav_with<R, RFut, T, TFut>(
    credential: &DictationCredential,
    can_dispatch: DispatchGate,
    resolve: R,
    send: T,
) -> Result<TranscriptionResult, SttJobError>
where
    R: FnOnce() -> RFut,
    RFut: Future<Output = Result<ResolvedKey, SttJobError>>,
    T: FnOnce(Arc<ResolvedKey>) -> TFut,
    TFut: Future<Output = ProviderResult>,
{
    if !can_dispatch() {
        return Err(job_canceled());
    }
    let api_key = credential.resolve_with(resolve).await?;
    if !can_dispatch() {
        return Err(job_canceled());
    }
    credential.send(api_key, send, provider_error).await
}

pub(super) fn build_transcription_request(
    audio: &crate::audio::NativeAudioArtifact,
    settings: &FrozenJobSettings,
) -> TranscriptionRequest {
    build_wav_request(audio.whole_wav(), settings)
}

pub(super) fn build_wav_request(
    audio: std::sync::Arc<[u8]>,
    settings: &FrozenJobSettings,
) -> TranscriptionRequest {
    TranscriptionRequest {
        audio,
        mime_type: "audio/wav".to_string(),
        file_name: "echo-dictation.wav".to_string(),
        language: settings.language.clone(),
        dynamic_languages: match &settings.language_context {
            crate::services::dictation::LanguageContext::Dynamic(ids) => ids.clone(),
            _ => Vec::new(),
        },
        prompt: settings.prompt.clone(),
        keyterms: settings.keyterms.clone(),
        options: settings.options,
        diagnostics: settings.diagnostics,
    }
}

pub(super) struct TranscriptionContext<'a, R: tauri::Runtime> {
    pub app: &'a AppHandle<R>,
    pub jobs: &'a TranscriptionJobs,
    pub capture: &'a DesktopAudioCapture,
    pub owner: &'a TrustedCaptureOwner,
}

pub(super) struct LeasedArtifact {
    pub route: Option<Arc<FrozenJobSettings>>,
    pub replacements: Arc<Matcher>,
    pub lease_id: String,
    pub audio: crate::audio::NativeAudioArtifact,
}

pub(super) async fn read_bundle(
    capture: &DesktopAudioCapture,
    owner: &TrustedCaptureOwner,
    request: &JobRequest,
    require_complete: bool,
) -> Result<LeasedArtifact, SttJobError> {
    let capture = capture.clone();
    let owner = owner.clone();
    let artifact_id = request.artifact_id.clone();
    let request = request.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let lease = capture
            .lease_artifact(owner.clone(), artifact_id.clone())
            .map_err(artifact_error)?;
        let audio = capture
            .read_artifact(owner.clone(), artifact_id.clone(), lease.lease_id.clone())
            .map_err(|error| {
                let _ = capture.release_artifact(ArtifactReleaseRequest {
                    owner: owner.clone(),
                    artifact_id: artifact_id.clone(),
                    lease_id: lease.lease_id.clone(),
                    disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
                });
                artifact_error(error)
            })?;
        if !(artifact_matches_job(&audio, &request)
            || (!require_complete && artifact_identity_matches(&audio, &request)))
        {
            let _ = capture.release_artifact(ArtifactReleaseRequest {
                owner,
                artifact_id,
                lease_id: lease.lease_id,
                disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
            });
            return Err(SttJobError::invalid());
        }
        Ok(LeasedArtifact {
            route: lease.route,
            replacements: lease.replacements,
            lease_id: lease.lease_id,
            audio,
        })
    })
    .await
    .map_err(|_| artifact_unavailable())?
}

fn artifact_matches_job(audio: &crate::audio::NativeAudioArtifact, request: &JobRequest) -> bool {
    audio.is_complete && artifact_identity_matches(audio, request)
}

fn artifact_identity_matches(
    audio: &crate::audio::NativeAudioArtifact,
    request: &JobRequest,
) -> bool {
    audio.metadata.artifact_id == request.artifact_id
        && audio.metadata.session_id == request.session_id
        && audio.metadata.intent_id == request.artifact_intent_id
}

pub(super) async fn finish_transcription(
    context: &TranscriptionContext<'_, impl tauri::Runtime>,
    job: ActiveJob,
    artifact: LeasedArtifact,
    result: Result<DictationCompletion, SttJobError>,
) -> Result<TranscribeArtifactResult, SttJobError> {
    let completion = match finish_provider_work(
        context.capture,
        context.owner,
        context.jobs,
        &job,
        artifact,
        result,
    )
    .await
    {
        Ok(completion) => completion,
        Err(error) => return finish_failure(context.app, context.jobs, &job, error),
    };
    persist_success(context.app, context.jobs, job, completion)
}

pub(super) async fn finish_provider_work(
    capture: &DesktopAudioCapture,
    owner: &TrustedCaptureOwner,
    jobs: &TranscriptionJobs,
    job: &ActiveJob,
    artifact: LeasedArtifact,
    result: Result<DictationCompletion, SttJobError>,
) -> Result<SuccessfulTranscription, SttJobError> {
    let provider = match result {
        Ok(result) => result,
        Err(error) => {
            let _ = release(
                ArtifactCleanup::new(capture, owner, job, &artifact),
                ArtifactReleaseDisposition::Discard,
            )
            .await;
            return Err(error);
        }
    };
    let cleanup_warning = release(
        ArtifactCleanup::new(capture, owner, job, &artifact),
        ArtifactReleaseDisposition::Discard,
    )
    .await
    .err()
    .map(|_| EchoErrorCode::CaptureFailed);
    if jobs.is_cancelled(job)? {
        jobs.complete_failure(job)?;
        return Err(job_canceled());
    }
    Ok(SuccessfulTranscription {
        audio: artifact.audio.metadata,
        provider,
        cleanup_warning,
    })
}

struct ArtifactCleanup<'a> {
    capture: &'a DesktopAudioCapture,
    owner: &'a TrustedCaptureOwner,
    job: &'a ActiveJob,
    artifact: &'a LeasedArtifact,
}

impl<'a> ArtifactCleanup<'a> {
    fn new(
        capture: &'a DesktopAudioCapture,
        owner: &'a TrustedCaptureOwner,
        job: &'a ActiveJob,
        artifact: &'a LeasedArtifact,
    ) -> Self {
        Self {
            capture,
            owner,
            job,
            artifact,
        }
    }
}

async fn release(
    cleanup: ArtifactCleanup<'_>,
    disposition: ArtifactReleaseDisposition,
) -> Result<(), SttJobError> {
    let capture = cleanup.capture.clone();
    let owner = cleanup.owner.clone();
    let artifact_id = cleanup.job.request.artifact_id.clone();
    let lease_id = cleanup.artifact.lease_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        capture
            .release_artifact(ArtifactReleaseRequest {
                owner,
                artifact_id,
                lease_id,
                disposition,
            })
            .map_err(artifact_error)
    })
    .await
    .map_err(|_| artifact_unavailable())?
}

pub(super) fn emit_started(
    app: &AppHandle<impl tauri::Runtime>,
    job: &ActiveJob,
) -> Result<(), SttJobError> {
    let snapshot = app
        .state::<EchoRuntime>()
        .job_started_for_capture(job.job_sequence, &job.request.artifact_intent_id)
        .map_err(|_| runtime_unavailable())?;
    emit_state(app, &snapshot);
    emit_job(
        app,
        JobEvent {
            job_sequence: Some(job.job_sequence),
            session_id: &job.request.session_id,
            intent_id: &job.request.intent_id,
            state: "transcribing",
            error: None,
        },
    );
    Ok(())
}

pub(super) fn finish_failure<T>(
    app: &AppHandle<impl tauri::Runtime>,
    jobs: &TranscriptionJobs,
    job: &ActiveJob,
    error: SttJobError,
) -> Result<T, SttJobError> {
    if !jobs.complete_failure(job)? {
        return finish_canceled(app, job);
    }
    let snapshot = app
        .state::<EchoRuntime>()
        .job_failed(job.job_sequence, public_error(error.code))
        .map_err(|_| runtime_unavailable())?;
    emit_state(app, &snapshot);
    emit_job(
        app,
        JobEvent {
            job_sequence: Some(job.job_sequence),
            session_id: &job.request.session_id,
            intent_id: &job.request.intent_id,
            state: "failed",
            error: Some(error.code),
        },
    );
    Err(error)
}

fn finish_canceled<T>(
    app: &AppHandle<impl tauri::Runtime>,
    job: &ActiveJob,
) -> Result<T, SttJobError> {
    let snapshot = app
        .state::<EchoRuntime>()
        .job_cancelled(job.job_sequence)
        .map_err(|_| runtime_unavailable())?;
    emit_state(app, &snapshot);
    emit_job(
        app,
        JobEvent {
            job_sequence: Some(job.job_sequence),
            session_id: &job.request.session_id,
            intent_id: &job.request.intent_id,
            state: "canceled",
            error: None,
        },
    );
    Err(job_canceled())
}

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
