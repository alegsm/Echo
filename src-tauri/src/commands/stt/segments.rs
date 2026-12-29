use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;

use crate::audio::{
    ArtifactReleaseDisposition, ArtifactReleaseRequest, CaptureError, CaptureEvent, CapturePhase,
    CaptureReservation, DesktopAudioCapture, RegularDrafts, TrustedCaptureOwner,
};
use crate::providers::live::deepgram::Nova3Live;
use crate::providers::live::scribe::ScribeLive;
use crate::providers::live::LiveAdapter;
use crate::providers::{self, ProviderId, TranscriptionResult};
use crate::services::credentials::polish::{KeyMetadata, KeyRef, ResolvedKey};
use crate::services::credentials::CredentialService;
use crate::services::dictation::fallback::{Failure, Fallback, Open};
use crate::services::dictation::live::{self, LiveControl, LiveInput, LivePublisher, LiveRun};
use crate::services::dictation::{
    AcceptDraft, ActiveJob, DispatchGate, FrozenJobSettings, JobRequest, KeyFuture, LocalRecovery,
    SegmentProvider, SegmentPublisher, SegmentedDictation, StartJob, SttJobError, SttJobErrorCode,
    SttJobStage,
};
use crate::services::repeat_paste::RepeatPaste;
use crate::services::transcription_jobs::{
    too_many_jobs, LastSteps, TranscriptionJobs, MAX_ACTIVE_JOBS,
};
use crate::storage::{
    EchoStorage, KeyStatus, PersistedSettings, SettingsUpdate, TranscriptionSource, UsagePurpose,
};

use super::errors::{
    artifact_error, artifact_message, artifact_unavailable, history_error, job_canceled,
    missing_key, provider_error, provider_message,
};
use super::events::overlay_waits;
use super::pipeline::{self, TranscriptionContext};
use super::settings::{
    nova_3_options, open_fallback, record_key_status, resolve_credential, resolve_key_at_start,
    scribe_options,
};
use super::{TranscribeArtifactRequest, TranscribeArtifactResult};

#[derive(Clone)]
pub(crate) struct CaptureDictations {
    work: Arc<Work>,
    entries: Arc<Mutex<HashMap<String, Arc<CaptureDictation>>>>,
    capturing: Arc<Mutex<Option<String>>>,
    partial_publisher: SegmentPublisher,
    live_publisher: LivePublisher,
    live_start: Arc<Mutex<Option<PendingLive>>>,
    #[cfg(test)]
    test_deadlines: Arc<Mutex<Option<TestDeadlines>>>,
}

/// Counts what ends a waiting repeat, also after it is over.
#[derive(Default)]
struct Work(Mutex<(u64, LastSteps)>);

impl Work {
    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, LastSteps)> {
        self.0.lock().expect("work counter")
    }

    fn note(&self, session_id: &str) {
        let mut work = self.lock();
        work.0 += 1;
        work.1.note(session_id);
    }
}

#[cfg(test)]
impl Default for CaptureDictations {
    fn default() -> Self {
        Self::with_partial_publisher(Arc::new(|_| {}))
    }
}

/// The last recording that starts live. It waits here for its first callback, and then for the
/// overlay to confirm that its key press dictates.
struct PendingLive {
    /// Names the capture. Its route and replacements are cleared and it holds no audio; the
    /// microphone choice and sound volume stay.
    reservation: CaptureReservation,
    control: LiveControl,
    /// Empty until the recording has begun.
    session_id: Arc<OnceLock<String>>,
    /// Lets the audio go. The one confirmation takes it.
    release: Option<oneshot::Sender<()>>,
    /// `None` once the recording has begun.
    run: Option<LiveRun>,
    /// There was no room for it, so its finished audio must not become a recorded dictation.
    refused: bool,
}

struct Recovery {
    epoch: u64,
    claim: OnceLock<crate::services::local_engine::Activity>,
    token: String,
    expires: Instant,
    original: Weak<FrozenJobSettings>,
    /// The first run was the local fallback of a Hosted recording. It gets no second retry.
    fallback: bool,
}

struct Interruption {
    expires: Instant,
    token: String,
    _activity: crate::services::runtime::PendingInterruption,
    reset: OnceLock<Arc<crate::services::local_engine::Engine>>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InterruptionOffer {
    token: String,
    expires_in_ms: u64,
}

struct CaptureDictation {
    interruption: OnceLock<Interruption>,
    timer_generation: std::sync::atomic::AtomicU64,
    capture: Option<DesktopAudioCapture>,
    sealed: AtomicBool,
    route: Arc<OnceLock<FrozenJobSettings>>,
    recovery: Option<Recovery>,
    run: Arc<SegmentedDictation>,
    request: JobRequest,
    reads: tauri::async_runtime::Mutex<()>,
    released: AtomicBool,
    release_timer: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

#[cfg(test)]
#[derive(Default)]
struct TestDeadlines {
    now: std::time::Duration,
    pending: Vec<TestDeadline>,
}

#[cfg(test)]
struct TestDeadline {
    at: std::time::Duration,
    canceled: std::sync::mpsc::Receiver<()>,
    entry: Weak<CaptureDictation>,
    generation: u64,
    on_retired: Arc<dyn Fn(Vec<ActiveJob>) + Send + Sync>,
}

struct NativeProvider<R: tauri::Runtime> {
    app: AppHandle<R>,
    client: reqwest::Client,
    credential: pipeline::DictationCredential,
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    loopback: Option<Loopback>,
}

/// Answers the pieces of a recording on this machine.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[derive(Clone)]
struct Loopback {
    client: reqwest::Client,
    origin: String,
}

/// Lets a test watch the key cell of every recording.
#[cfg(test)]
struct OnCredential(Box<dyn Fn(&pipeline::DictationCredential) + Send + Sync>);

async fn transcribe_segment_with<R, RFut, T, TFut>(
    credential: &pipeline::DictationCredential,
    can_dispatch: DispatchGate,
    resolve: R,
    send: T,
) -> Result<TranscriptionResult, SttJobError>
where
    R: FnOnce() -> RFut,
    RFut: Future<Output = Result<ResolvedKey, SttJobError>>,
    T: FnOnce(Arc<ResolvedKey>) -> TFut,
    TFut: Future<Output = pipeline::ProviderResult>,
{
    let key = credential.resolve_with(resolve).await?;
    if !can_dispatch() {
        return Err(job_canceled());
    }
    let failed = |error: providers::ProviderError| {
        if error.code == providers::ProviderErrorCode::Silence {
            SttJobError::new(
                SttJobErrorCode::ProviderSilence,
                SttJobStage::Provider,
                true,
                "The segment contained no speech.",
            )
        } else {
            provider_error(error)
        }
    };
    credential.send(key, send, failed).await
}

/// Reaches the saved-key metadata from a correction that runs outside a command.
struct AppKeyMetadata<R: tauri::Runtime>(AppHandle<R>);

impl<R: tauri::Runtime> KeyMetadata for AppKeyMetadata<R> {
    fn storage(&self) -> &EchoStorage {
        self.0.state::<EchoStorage>().inner()
    }
    fn publish(&self, update: &SettingsUpdate) {
        crate::commands::storage::events::emit_settings(&self.0, update);
    }
}

impl<R: tauri::Runtime> SegmentProvider for NativeProvider<R> {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let provider = settings.hosted_provider()?;
            if settings.has_fallback() {
                self.credential.yield_to_local();
            }
            let resolve_settings = settings.clone();
            transcribe_segment_with(
                &self.credential,
                can_dispatch,
                move || resolve_key_at_start(&self.app, resolve_settings),
                move |key| async move {
                    let request = pipeline::build_wav_request(audio, &settings);
                    let key = key.as_str();
                    let measured = (&settings.usage, UsagePurpose::Segment);
                    if !settings.has_fallback() {
                        #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
                        if let Some(server) = &self.loopback {
                            let (client, origin) = (&server.client, &server.origin);
                            return providers::send_segment(
                                client, provider, &request, key, origin, measured,
                            )
                            .await;
                        }
                        return providers::transcribe_segment(
                            &self.client,
                            provider,
                            &request,
                            key,
                            measured,
                        )
                        .await;
                    }
                    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
                    if let Some(server) = &self.loopback {
                        let (client, origin) = (&server.client, &server.origin);
                        return providers::send_once(
                            client, provider, &request, key, origin, measured,
                        )
                        .await;
                    }
                    providers::transcribe_once(provider, &request, key, measured).await
                },
            )
            .await
        })
    }
    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let request = pipeline::build_wav_request(audio, &settings);
            pipeline::transcribe_strict_wav(
                &self.app,
                &self.client,
                &self.credential,
                settings,
                (request, UsagePurpose::Repair),
                can_dispatch,
            )
            .await
        })
    }

    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        audio: crate::audio::NativeAudioArtifact,
        can_dispatch: DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let request = pipeline::build_transcription_request(&audio, &settings);
            pipeline::transcribe_strict_wav(
                &self.app,
                &self.client,
                &self.credential,
                settings,
                (request, UsagePurpose::Whole),
                can_dispatch,
            )
            .await
        })
    }

    fn accepted_key(&self) -> Option<KeyRef> {
        self.credential.accepted()
    }

    fn key_is_current(&self) -> bool {
        self.credential.is_current()
    }

    fn has_sent(&self) -> bool {
        self.credential.has_sent()
    }

    fn retire(&self) {
        self.credential.retire();
    }

    fn live_key(&self, settings: FrozenJobSettings, saved: Option<KeyRef>) -> KeyFuture<'_> {
        Box::pin(async move {
            let service = self.app.state::<CredentialService>();
            let saved = saved
                .filter(|key| service.polish.is_current(*key))
                .ok_or_else(missing_key)?;
            let key = self
                .credential
                .resolve_with(|| resolve_credential(&self.app, settings))
                .await?;
            // The key may have changed before the read or shown itself changed in it. From here
            // on the session looks at this key itself, until the upgrade is sent and after it.
            if key.reference() != saved {
                return Err(missing_key());
            }
            Ok(key)
        })
    }

    fn refuse_key(&self, key: KeyRef) {
        self.credential.refused(key);
    }

    fn live_error(&self, code: SttJobErrorCode) -> SttJobError {
        let (stage, message) = match code {
            SttJobErrorCode::JobCanceled => return job_canceled(),
            SttJobErrorCode::MissingProviderKey => return missing_key(),
            SttJobErrorCode::InvalidAudio => (SttJobStage::Artifact, artifact_message(code)),
            _ => (SttJobStage::Provider, provider_message(code)),
        };
        SttJobError::new(code, stage, false, message)
    }
}

fn app_fallback(app: &AppHandle<impl tauri::Runtime>) -> Fallback {
    let (events, models) = (app.clone(), app.clone());
    let open: Open = Arc::new(move |choice, live| {
        let app = models.clone();
        Box::pin(async move {
            // Checking a model file or Apple Speech waits for the disk or another process.
            tauri::async_runtime::spawn_blocking(move || {
                open_fallback(
                    &choice,
                    &app.state::<Arc<crate::services::local_models::LocalModels>>(),
                    app.try_state::<crate::services::apple_speech::AppleSpeech>()
                        .as_deref(),
                    &live,
                )
            })
            .await
            .ok()
            .flatten()
        })
    });
    #[cfg(test)]
    let open = app
        .try_state::<Open>()
        .map_or(open, |fake| fake.inner().clone());
    Fallback {
        open,
        notify: Arc::new(move |job, stage| {
            super::events::emit_job(
                &events,
                super::events::JobEvent {
                    job_sequence: Some(job.job_sequence),
                    session_id: &job.request.session_id,
                    intent_id: &job.request.intent_id,
                    state: stage.as_str(),
                    error: None,
                },
            );
        }),
    }
}

impl CaptureDictations {
    pub(crate) fn with_partial_publisher(partial_publisher: SegmentPublisher) -> Self {
        Self {
            entries: Arc::default(),
            work: Arc::default(),
            capturing: Arc::default(),
            partial_publisher,
            live_publisher: Arc::new(|_| {}),
            live_start: Arc::default(),
            #[cfg(test)]
            test_deadlines: Arc::default(),
        }
    }

    pub(crate) fn with_live_previews(self, live_publisher: LivePublisher) -> Self {
        Self {
            live_publisher,
            ..self
        }
    }

    fn partial_publisher_for_dictation(&self) -> SegmentPublisher {
        let publish = self.partial_publisher.clone();
        #[cfg(target_os = "macos")]
        {
            let marked = AtomicBool::new(false);
            Arc::new(move |event| {
                let has_text = !event.text.trim().is_empty();
                publish(event);
                if has_text && !marked.swap(true, Ordering::AcqRel) {
                    crate::services::performance::mark_partial();
                }
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            publish
        }
    }

    fn live_start(&self) -> std::sync::MutexGuard<'_, Option<PendingLive>> {
        self.live_start.lock().expect("live start lock")
    }

    /// Whether the finished recording of `intent_id` was live and found no room.
    fn refused_live(&self, intent_id: &str) -> bool {
        let start = self.live_start();
        start
            .as_ref()
            .is_some_and(|start| start.refused && start.reservation.intent_id == intent_id)
    }

    /// Ends every live dictation that the provider still has. One the local model finishes stays.
    fn supersede_live(&self, jobs: &TranscriptionJobs) -> Vec<ActiveJob> {
        let entries: Vec<_> = self
            .entries
            .lock()
            .expect("dictation registry")
            .values()
            .cloned()
            .collect();
        let live = entries.iter().filter(|entry| entry.run.is_streaming());
        live.filter_map(|entry| {
            let request = &entry.request;
            let job = self.cancel_session(&request.intent_id, Some(&request.session_id));
            // Its capture may still announce the finished recording. No job may follow then.
            let _ = jobs.cancel(&request.owner, &request.session_id, &request.intent_id);
            job
        })
        .collect()
    }

    fn native_entry(
        &self,
        app: &AppHandle<impl tauri::Runtime>,
        request: JobRequest,
        recovery: Option<Recovery>,
    ) -> Arc<CaptureDictation> {
        let jobs = app.state::<TranscriptionJobs>().inner().clone();
        let handle = app.clone();
        let registry = jobs.clone();
        let route = Arc::new(OnceLock::<FrozenJobSettings>::new());
        let frozen = route.clone();
        let start_job = Arc::new(move |request: &JobRequest| {
            let settings = frozen.get().ok_or_else(SttJobError::invalid)?.clone();
            let mut request = request.clone();
            request.created_at = handle
                .state::<EchoStorage>()
                .current_timestamp()
                .map_err(history_error)?;
            let mut job = registry.admit_initial(request, settings)?;
            job.settings.usage.waits = overlay_waits(handle.clone(), &job);
            if let Err(e) = pipeline::emit_started(&handle, &job) {
                registry.complete_failure(&job)?;
                return Err(e);
            }
            Ok(job)
        });
        let provider = Arc::new(NativeProvider {
            app: app.clone(),
            client: app.state::<reqwest::Client>().inner().clone(),
            credential: pipeline::DictationCredential::recording({
                let app = app.clone();
                move |key| {
                    record_key_status(&app, key, KeyStatus::Invalid);
                }
            }),
            #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
            loopback: app.try_state::<Loopback>().map(|l| l.inner().clone()),
        });
        #[cfg(test)]
        if let Some(watch) = app.try_state::<OnCredential>() {
            (watch.0)(&provider.credential);
        }
        #[cfg(test)]
        let provider = app
            .try_state::<Arc<dyn SegmentProvider>>()
            .map_or(provider as Arc<dyn SegmentProvider>, |fake| {
                fake.inner().clone()
            });
        let mut entry = self.entry(request, jobs, provider, start_job, route, recovery);
        if let Some(runtime) = app.try_state::<crate::services::runtime::EchoRuntime>() {
            let _ = entry
                .run
                .polish_diagnostics
                .set(crate::services::polish::Diagnostics::new(
                    runtime.inner().clone(),
                    #[cfg(test)]
                    app.try_state::<crate::services::polish::Records>()
                        .map(|r| r.inner().clone()),
                ));
        }
        let markers = Arc::new(AppKeyMetadata(app.clone()));
        let _ = entry.run.polish_markers.set(markers);
        let _ = entry.run.fallback.set(app_fallback(app));
        if entry.recovery.as_ref().is_some_and(|saved| saved.fallback) {
            entry.run.retry_fallback();
        }
        entry.capture = Some(app.state::<DesktopAudioCapture>().inner().clone());
        Arc::new(entry)
    }

    fn entry(
        &self,
        request: JobRequest,
        jobs: TranscriptionJobs,
        provider: Arc<dyn SegmentProvider>,
        start_job: StartJob,
        route: Arc<OnceLock<FrozenJobSettings>>,
        recovery: Option<Recovery>,
    ) -> CaptureDictation {
        CaptureDictation {
            capture: None,
            sealed: AtomicBool::new(recovery.is_some()),
            route,
            recovery,
            run: SegmentedDictation::new_with_publisher(
                request.clone(),
                jobs,
                provider,
                start_job,
                self.partial_publisher_for_dictation(),
            ),
            request,
            reads: tauri::async_runtime::Mutex::new(()),
            released: AtomicBool::new(false),
            release_timer: Mutex::new(None),
            interruption: Default::default(),
            timer_generation: Default::default(),
        }
    }

    #[cfg(test)]
    fn get_with(
        &self,
        request: JobRequest,
        jobs: TranscriptionJobs,
        provider: Arc<dyn SegmentProvider>,
        start_job: StartJob,
    ) -> Result<Arc<CaptureDictation>, SttJobError> {
        self.register(request, |request| {
            Arc::new(self.entry(request, jobs, provider, start_job, Arc::default(), None))
        })
    }

    // Only the native event sink can register an initial artifact.
    fn register(
        &self,
        request: JobRequest,
        create: impl FnOnce(JobRequest) -> Arc<CaptureDictation>,
    ) -> Result<Arc<CaptureDictation>, SttJobError> {
        self.register_as(request, true, create)
    }

    /// `works` says whether the recording already counts as work, which ends a waiting repeat.
    fn register_as(
        &self,
        request: JobRequest,
        works: bool,
        create: impl FnOnce(JobRequest) -> Arc<CaptureDictation>,
    ) -> Result<Arc<CaptureDictation>, SttJobError> {
        if request.owner != "overlay" {
            return Err(SttJobError::invalid());
        }
        let mut entries = self.entries.lock().map_err(|_| SttJobError::invalid())?;
        entries.retain(|_, e| {
            e.released.load(Ordering::Acquire) || e.recovery.as_ref().is_none_or(Recovery::live)
        });
        if let Some(entry) = entries.get(&request.intent_id) {
            if entry.request.session_id != request.session_id
                || entry.request.artifact_id != request.artifact_id
            {
                return Err(SttJobError::invalid());
            }
            return Ok(entry.clone());
        }
        if entries.len() >= MAX_ACTIVE_JOBS {
            return Err(too_many_jobs());
        }
        drop(entries);
        let entry = create(request);
        let mut entries = self.entries.lock().map_err(|_| SttJobError::invalid())?;
        if entries.contains_key(&entry.request.intent_id) {
            return Err(SttJobError::invalid());
        }
        if entries.len() >= MAX_ACTIVE_JOBS {
            return Err(too_many_jobs());
        }
        if works {
            self.work.note(&entry.request.session_id);
        }
        entries.insert(entry.request.intent_id.clone(), entry.clone());
        Ok(entry)
    }

    fn lookup(
        &self,
        owner: &TrustedCaptureOwner,
        request: &TranscribeArtifactRequest,
        token: Option<&str>,
    ) -> Result<Arc<CaptureDictation>, SttJobError> {
        self.entries
            .lock()
            .map_err(|_| SttJobError::invalid())?
            .get(&request.intent_id)
            .filter(|e| {
                e.sealed.load(Ordering::Acquire)
                    && e.request.owner == owner.as_str()
                    && e.request.session_id == request.session_id
                    && e.request.artifact_id == request.artifact_id
                    && match (&e.recovery, token) {
                        (None, None) => e.interruption.get().is_none(),
                        (Some(recovery), Some(token)) => recovery.token == token && recovery.live(),
                        _ => false,
                    }
            })
            .cloned()
            .ok_or_else(SttJobError::invalid)
    }

    // Parakeet has one resident helper. Only a subsequent recording needs
    // its slot while a decision is pending. RESET follows accepted RUNs and
    // never submits another ordinal. Consent reopens the same frozen model.
    pub(crate) async fn yield_parakeet(&self, capture: &DesktopAudioCapture) {
        let pending: Vec<_> = self
            .entries
            .lock()
            .expect("dictation registry")
            .values()
            .filter(|e| {
                e.interruption
                    .get()
                    .is_some_and(|i| i.reset.get().is_none())
            })
            .cloned()
            .collect();
        for entry in pending {
            let _read = entry.reads.lock().await;
            if entry.released.load(Ordering::Acquire) {
                continue;
            }
            let owner = TrustedCaptureOwner::from_window_label("overlay");
            if entry.route.get().is_none() {
                let Ok(bundle) = pipeline::read_bundle(capture, &owner, &entry.request, true).await
                else {
                    continue;
                };
                entry.bind(&bundle);
                let _ =
                    release_snapshot(capture.clone(), owner, &entry.request, bundle.lease_id).await;
            }
            if let Some(engine) = entry.route.get().and_then(|route| route.local.as_ref()) {
                if engine.model() != crate::storage::APPLE_MODEL && engine.finish().await.is_ok() {
                    let _ = entry.interruption.get().unwrap().reset.set(engine.clone());
                }
            }
        }
    }

    pub(crate) fn offer(
        &self,
        audio: &crate::audio::AudioArtifactMetadata,
    ) -> Option<InterruptionOffer> {
        let entries = self.entries.lock().ok()?;
        let entry = entries.get(&audio.intent_id)?;
        if entry.request.artifact_id != audio.artifact_id
            || entry.request.session_id != audio.session_id
            || !entry.sealed.load(Ordering::Acquire)
            || entry.released.load(Ordering::Acquire)
        {
            return None;
        }
        let pending = entry.interruption.get()?;
        let expires_in_ms = pending
            .expires
            .checked_duration_since(Instant::now())?
            .as_millis() as u64;
        (expires_in_ms > 0).then(|| InterruptionOffer {
            token: pending.token.clone(),
            expires_in_ms,
        })
    }

    fn expire_unreleased(
        &self,
        expected: &Weak<CaptureDictation>,
        generation: u64,
    ) -> Vec<ActiveJob> {
        let Some(entry) = expected.upgrade() else {
            return Vec::new();
        };
        {
            let mut entries = self.entries.lock().expect("dictation registry");
            if !entries
                .get(&entry.request.intent_id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
                || entry.timer_generation.load(Ordering::Acquire) != generation
                || entry.released.load(Ordering::Acquire)
            {
                return Vec::new();
            }
            entries.remove(&entry.request.intent_id);
        }
        entry.cancel();
        entry.run.job().into_iter().collect()
    }

    fn arm_release_deadline(
        &self,
        artifact_id: &str,
        timeout: std::time::Duration,
        on_retired: Arc<dyn Fn(Vec<ActiveJob>) + Send + Sync>,
    ) {
        let Some((entry, timer, generation)) = self.entries.lock().ok().and_then(|entries| {
            let entry = entries
                .values()
                .find(|entry| entry.request.artifact_id == artifact_id)?;
            let timer = entry.release_deadline();
            Some((
                entry.clone(),
                timer,
                entry.timer_generation.load(Ordering::Acquire),
            ))
        }) else {
            return;
        };
        // Renewing a snapshot lease must never extend an unanswered interruption.
        let now = Instant::now();
        let expires = entry
            .interruption
            .get()
            .map_or(now + timeout, |i| i.expires);
        #[cfg(test)]
        if let Some(clock) = self.test_deadlines.lock().unwrap().as_mut() {
            clock.pending.push(TestDeadline {
                at: clock.now + expires.saturating_duration_since(now),
                canceled: timer,
                generation,
                entry: Arc::downgrade(&entry),
                on_retired,
            });
            return;
        }
        let registry = self.clone();
        let expected = Arc::downgrade(&entry);
        tauri::async_runtime::spawn(async move {
            let expired = tauri::async_runtime::spawn_blocking(move || {
                matches!(
                    timer.recv_timeout(expires.saturating_duration_since(Instant::now())),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                )
            })
            .await
            .unwrap_or(false);
            if expired {
                on_retired(registry.expire_unreleased(&expected, generation));
            }
        });
    }

    #[cfg(test)]
    async fn advance_deadlines(&self, duration: std::time::Duration) {
        let expired = {
            let mut clock = self.test_deadlines.lock().unwrap();
            let clock = clock.as_mut().expect("manual deadlines enabled");
            clock.now += duration;
            let pending = std::mem::take(&mut clock.pending);
            let (expired, pending): (Vec<TestDeadline>, Vec<TestDeadline>) =
                pending.into_iter().partition(|timer| timer.at <= clock.now);
            clock.pending = pending;
            expired
        };
        for timer in expired {
            if matches!(
                timer.canceled.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                (timer.on_retired)(self.expire_unreleased(&timer.entry, timer.generation));
            }
        }
    }

    fn capture_deadline_event(
        &self,
        event: &CaptureEvent,
        timeout: std::time::Duration,
        on_retired: Arc<dyn Fn(Vec<ActiveJob>) + Send + Sync>,
    ) {
        let terminal_idle = event.phase == CapturePhase::Idle && event.outcome != "stop_requested";
        let stopped_intent = self.capturing.lock().ok().and_then(|mut current| {
            if terminal_idle {
                let stopped = event
                    .intent_id
                    .clone()
                    .or_else(|| event.error.is_none().then(|| current.clone()).flatten());
                if stopped == *current {
                    current.take();
                }
                stopped
            } else {
                if event.intent_id.is_some() {
                    *current = event.intent_id.clone();
                }
                None
            }
        });
        if terminal_idle && event.error.is_some() {
            // A revoked permission reservation never attached to a session or owned a job.
            if event.outcome == "recopy_gesture" && event.session_id.is_none() {
                return;
            }
            if let Some(intent_id) = &event.intent_id {
                // The job of a live recording runs before its capture is known to succeed, so
                // every error of that capture retires it.
                let entry = self.entries.lock().ok();
                let entry = entry.and_then(|entries| entries.get(intent_id).cloned());
                let began_live = entry.is_some_and(|entry| entry.run.began_live());
                let job = self.cancel_session(intent_id, event.session_id.as_deref());
                if let Some(job) = job.filter(|_| {
                    began_live
                        || event.interrupted
                        || matches!(
                            event.error,
                            Some(
                                crate::audio::CaptureErrorCode::VoiceIsolationUnavailable
                                    | crate::audio::CaptureErrorCode::CaptureCancelled
                            )
                        )
                }) {
                    on_retired(vec![job]);
                }
            }
            return;
        }
        let artifact_id = if matches!(event.outcome, "segment_closed" | "artifact_created") {
            event.artifact_id.clone()
        } else if terminal_idle {
            stopped_intent.and_then(|intent_id| {
                self.entries
                    .lock()
                    .ok()?
                    .get(&intent_id)
                    .map(|entry| entry.request.artifact_id.clone())
            })
        } else {
            None
        };
        if let Some(artifact_id) = artifact_id {
            self.arm_release_deadline(&artifact_id, timeout, on_retired);
        }
    }

    // A sealed artifact awaiting renderer release counts even before a job exists.
    // Suspended interruptions can still own a job, but no longer dispatch work.
    pub(crate) fn idle_epoch(&self, jobs: &TranscriptionJobs) -> Option<(u64, u64)> {
        let entries = self.entries.try_lock().ok()?;
        let dormant = Self::dormant(&entries, None)?;
        Some((self.work.lock().0, jobs.idle_sequence(&dormant)?))
    }

    /// Like `idle_epoch`, as if the recording whose session `own` answers had done nothing yet. Once
    /// its audio is finished it counts like any other. It may still use the registry while it ends,
    /// so this waits for the lock.
    pub(crate) fn idle_epoch_beside(
        &self,
        jobs: &TranscriptionJobs,
        own: impl FnOnce() -> Option<String>,
    ) -> Option<(u64, u64)> {
        let entries = self.entries.lock().ok()?;
        // A capture gets its session before its entry. Asked only now, none means no entry either.
        let own = own();
        let own = own.as_deref();
        let dormant = Self::dormant(&entries, own)?;
        let work = {
            let work = self.work.lock();
            work.1.others(own, work.0)
        };
        Some((work, jobs.idle_sequence_beside(&dormant, own)?))
    }

    /// The suspended interruptions, or `None` while anything but them and the session `own` may work.
    fn dormant<'a>(
        entries: &'a HashMap<String, Arc<CaptureDictation>>,
        own: Option<&str>,
    ) -> Option<Vec<(&'a str, &'a str)>> {
        let mut dormant = Vec::new();
        for entry in entries.values() {
            if entry.released.load(Ordering::Acquire)
                || entry
                    .recovery
                    .as_ref()
                    .is_some_and(|r| r.claim.get().is_some())
            {
                return None;
            }
            if entry.interruption.get().is_some() {
                dormant.push((
                    entry.request.intent_id.as_str(),
                    entry.request.session_id.as_str(),
                ));
            } else if entry.recovery.is_none()
                && (entry.sealed.load(Ordering::Acquire)
                    || own != Some(entry.request.session_id.as_str()))
            {
                return None;
            }
        }
        Some(dormant)
    }

    pub(crate) fn validate_session(
        &self,
        intent_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), SttJobError> {
        let entries = self.entries.lock().map_err(|_| SttJobError::invalid())?;
        if let Some(entry) = entries.get(intent_id) {
            if session_id.is_some_and(|session| session != entry.request.session_id) {
                return Err(SttJobError::invalid());
            }
        }
        Ok(())
    }

    fn retire(&self, entry: &Arc<CaptureDictation>) {
        if let Ok(mut entries) = self.entries.lock() {
            if !entries
                .get(&entry.request.intent_id)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
            {
                return;
            }
            entries.remove(&entry.request.intent_id);
        }
        entry.cancel();
    }

    #[cfg(test)]
    fn cancel(&self, intent_id: &str) {
        self.cancel_session(intent_id, None);
    }

    pub(crate) fn cancel_session(
        &self,
        intent_id: &str,
        session: Option<&str>,
    ) -> Option<ActiveJob> {
        let removed = self.entries.lock().ok().and_then(|mut entries| {
            let entry = entries.get(intent_id)?;
            if session.is_some_and(|id| entry.request.session_id != id) {
                return None;
            }
            entries.remove(intent_id)
        });
        let entry = removed?;
        entry.cancel();
        entry.run.job()
    }

    pub(crate) fn cancel_all(&self) -> Vec<ActiveJob> {
        let removed = self
            .entries
            .lock()
            .map(|mut entries| std::mem::take(&mut *entries))
            .unwrap_or_default();
        removed
            .into_values()
            .filter_map(|entry| {
                entry.cancel();
                entry.run.job()
            })
            .collect()
    }

    // Called by the blocking settings worker while new claims are excluded.
    pub(crate) fn revoke_recoveries(&self) {
        let removed: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .extract_if(|_, entry| {
                entry.recovery.is_some() && !entry.released.load(Ordering::Acquire)
            })
            .map(|(_, entry)| entry)
            .collect();
        for entry in removed {
            if !entry.release() {
                entry.discard_now();
            }
        }
    }
}

/// A newer recording ends every older live one, its delivery included. Recorded dictations and
/// those the local model finishes go on.
pub(crate) fn revoke_superseded(app: &AppHandle<impl tauri::Runtime>) {
    let Some(jobs) = app.try_state::<TranscriptionJobs>() else {
        return;
    };
    if let Some(dictations) = app.try_state::<CaptureDictations>() {
        emit_retired(app, dictations.supersede_live(&jobs));
    }
    jobs.revoke_superseded();
}

/// The adapter of a recording that is live by its frozen settings. Every provider is named, so a
/// new one must say what it does here.
fn live_adapter(route: &FrozenJobSettings) -> Option<Box<dyn LiveAdapter>> {
    if !route.live {
        return None;
    }
    match route.hosted_provider().ok()? {
        ProviderId::ElevenLabsScribeV3 => Some(Box::new(scribe_live(route)?)),
        ProviderId::DeepgramNova3 => Some(Box::new(Nova3Live::new(&nova_3_options(route)))),
        ProviderId::GroqWhisperTurbo | ProviderId::OpenAiTranscribe => None,
    }
}

/// The adapter for Scribe v3 Live.
fn scribe_live(route: &FrozenJobSettings) -> Option<ScribeLive> {
    route.live.then(|| ScribeLive::new(&scribe_options(route)))
}

/// The saved key of the Hosted model in `settings`, which is the only one that may carry the
/// recording frozen from them. Call it inside the read of those settings, before another write can
/// land. It looks only into Echo's memory.
pub(crate) fn key_at_start(
    app: &AppHandle<impl tauri::Runtime>,
    settings: &PersistedSettings,
) -> Option<KeyRef> {
    if settings.transcription_source != TranscriptionSource::Hosted {
        return None;
    }
    let provider = ProviderId::try_from(settings.provider_id.as_str()).ok()?;
    app.try_state::<CredentialService>()?
        .saved_key(settings, provider)
}

/// Makes a recording live if its frozen settings say so. The audio waits in memory until
/// `capture_event` sees the first callback and `confirm_live` lets it go. `saved_key` is what
/// `key_at_start` answered for those settings. It is not looked up again here.
pub(crate) fn prepare_live(
    app: &AppHandle<impl tauri::Runtime>,
    reservation: &CaptureReservation,
    saved_key: Option<KeyRef>,
) -> Option<LiveInput> {
    if reservation.purpose != crate::audio::CapturePurpose::PushToTalk {
        return None;
    }
    let route = reservation.route.as_ref()?;
    route.hosted_provider().ok()?;
    #[cfg(not(test))]
    let adapter = live_adapter(route)?;
    #[cfg(test)]
    let live::LiveStart {
        adapter,
        confirmation,
    } = match app.try_state::<live::LiveFactory>() {
        Some(factory) => factory.start(route, &reservation.intent_id)?,
        None => {
            assert!(
                !route.live,
                "a test must give its live recording an address"
            );
            return None;
        }
    };
    let dictations = app.state::<CaptureDictations>();
    let runtime = tokio::runtime::Handle::current();
    let (queue, ingress) = live::queue(adapter.tail());
    let control = queue.control();
    let input = LiveInput::new(control.clone(), ingress, runtime.clone());
    let named = CaptureReservation {
        route: None,
        replacements: Default::default(),
        ..reservation.clone()
    };
    let (release, released) = oneshot::channel();
    let confirmed = {
        let (app, reservation, control) = (app.clone(), named.clone(), control.clone());
        async move {
            // The capture may have been canceled since. A stop ends it as well, but marks the
            // control first.
            released.await.is_ok()
                && (app.state::<DesktopAudioCapture>().is_current(&reservation)
                    || control.stopped().is_some())
        }
    };
    #[cfg(test)]
    let confirmed = async { confirmed.await && confirmation.await };
    let drafts = draft_target(reservation);
    #[cfg(test)]
    let drafts = observed(app, reservation, drafts);
    let session = Arc::<OnceLock<String>>::default();
    let (work, own) = (dictations.work.clone(), session.clone());
    *dictations.live_start() = Some(PendingLive {
        reservation: named,
        control,
        session_id: session,
        release: Some(release),
        run: Some(LiveRun {
            adapter,
            confirmation: Box::pin(confirmed),
            queue,
            route: route.clone(),
            saved_key,
            replacements: reservation.replacements.clone(),
            confirmed: Box::new(move || {
                work.note(own.get().expect("a recording that runs has a session"))
            }),
            newest: Arc::new(app.state::<DesktopAudioCapture>().newest(reservation)),
            publish: dictations.live_publisher.clone(),
            drafts,
            runtime,
        }),
        refused: false,
    });
    Some(input)
}

/// Lets the text of a recording that is sent in pieces be corrected while the user speaks, if its
/// frozen settings allow it.
pub(crate) fn prepare_drafts(
    app: &AppHandle<impl tauri::Runtime>,
    reservation: &CaptureReservation,
) -> Option<Arc<RegularDrafts>> {
    if reservation.live.is_some() {
        // `prepare_live` has set up its drafts already.
        return None;
    }
    let accept = draft_target(reservation);
    #[cfg(test)]
    let accept = observed(app, reservation, accept);
    let accept = accept?;
    app.state::<DesktopAudioCapture>()
        .prepare_drafts(reservation, accept)
}

/// Where the answers to the drafts of this recording go. `None` unless the overlay dictates it and
/// its frozen settings hold a permission for drafts that has not ended.
fn draft_target(reservation: &CaptureReservation) -> Option<AcceptDraft> {
    let ready = &reservation.route.as_ref()?.correction.as_ref()?.ready;
    let is_dictated = reservation.owner.as_str() == "overlay"
        && reservation.purpose == crate::audio::CapturePurpose::PushToTalk;
    (is_dictated && ready.gets_drafts() && !ready.revoked()).then_some(AcceptDraft::Preview)
}

/// Observes the answers for each recording of the app of one test.
#[cfg(test)]
pub(crate) struct DraftConsumer(pub Box<dyn Fn(&str) -> AcceptDraft + Send + Sync>);

/// The observer of this recording in place of its `target`, if the test has one. It is asked once for
/// each recording with drafts, and it cannot give drafts to any other.
#[cfg(test)]
fn observed(
    app: &AppHandle<impl tauri::Runtime>,
    reservation: &CaptureReservation,
    target: Option<AcceptDraft>,
) -> Option<AcceptDraft> {
    let target = target?;
    Some(match app.try_state::<DraftConsumer>() {
        Some(consumer) => (consumer.0)(&reservation.intent_id),
        None => target,
    })
}

/// Forgets a live start whose capture did not begin.
pub(crate) fn abandon_live(app: &AppHandle<impl tauri::Runtime>, intent_id: &str) {
    if let Some(dictations) = app.try_state::<CaptureDictations>() {
        dictations
            .live_start()
            .take_if(|start| start.reservation.intent_id == intent_id);
    }
}

/// Lets the audio of the running live recording go, or the drafts of one that is sent in pieces,
/// once, because the overlay decided that its key press dictates.
pub(crate) fn confirm_live(
    app: &AppHandle<impl tauri::Runtime>,
    intent_id: &str,
    session_id: &str,
) -> Result<(), CaptureError> {
    let dictations = app.state::<CaptureDictations>();
    // The overlay confirms only after the start reply, and `begin_live` has always run by then: the
    // capture thread calls it inside its first-callback event and sends the reply afterwards.
    let is_registered = || {
        let entries = dictations.entries.lock().expect("dictation registry");
        let entry = entries.get(intent_id);
        entry.is_some_and(|entry| entry.request.session_id == session_id)
    };
    let release = dictations
        .live_start()
        .as_mut()
        .filter(|start| {
            start.reservation.intent_id == intent_id
                && start.session_id.get().is_some_and(|id| id == session_id)
        })
        .filter(|start| {
            let capture = app.state::<DesktopAudioCapture>();
            let is_running =
                capture.is_current(&start.reservation) && start.control.stopped().is_none();
            // One that found no room ends by itself, and its release reports that.
            start.refused || is_running && is_registered()
        })
        .and_then(|start| start.release.take());
    let drafts = match &release {
        Some(_) => None,
        None => Some(
            app.state::<DesktopAudioCapture>()
                .confirm_drafts(intent_id, session_id)?,
        ),
    };
    if let Some(repeat) = app.try_state::<RepeatPaste>() {
        repeat.revoke_first(intent_id);
    }
    drop(drafts);
    if let Some(release) = release {
        // Nobody receives it when the recording has already failed. Its release reports why.
        let _ = release.send(());
    }
    Ok(())
}

/// Registers a live recording before anything of it is sent.
fn begin_live(
    app: &AppHandle<impl tauri::Runtime>,
    dictations: &CaptureDictations,
    request: JobRequest,
) {
    let run = dictations
        .live_start()
        .as_mut()
        .filter(|start| start.reservation.intent_id == request.intent_id)
        .and_then(|start| {
            let _ = start.session_id.set(request.session_id.clone());
            start.run.take()
        });
    let Some(run) = run else { return };
    let entry = dictations.register_as(request, false, |request| {
        dictations.native_entry(app, request, None)
    });
    match entry {
        Ok(entry) => {
            let _ = entry.route.set((*run.route).clone());
            entry.run.bind_replacements(run.replacements.clone());
            let _ = app
                .state::<crate::services::runtime::EchoRuntime>()
                .live_capture_began(&entry.request.intent_id);
            entry.run.stream(run);
        }
        Err(_) => {
            // Nobody waits for more of this recording. Its release reports the reason.
            run.queue.control().end_capture();
            if let Some(start) = &mut *dictations.live_start() {
                start.refused = true;
            }
        }
    }
}

fn captured(event: &CaptureEvent) -> Option<JobRequest> {
    let intent_id = event.intent_id.clone()?;
    Some(JobRequest {
        owner: "overlay".into(),
        artifact_id: event.artifact_id.clone()?,
        session_id: event.session_id.clone()?,
        intent_id: intent_id.clone(),
        artifact_intent_id: intent_id,
        created_at: String::new(),
    })
}

pub(crate) fn capture_event(app: &AppHandle<impl tauri::Runtime>, event: &CaptureEvent) {
    let dictations = app.state::<CaptureDictations>();
    if event.purpose != Some(crate::audio::CapturePurpose::PushToTalk) {
        return;
    }
    if event.interrupted && event.phase == CapturePhase::Stopping {
        let stopping = dictations.entries.lock().ok().and_then(|entries| {
            let entry = entries
                .get(event.intent_id.as_ref()?)
                .filter(|entry| Some(&entry.request.session_id) == event.session_id.as_ref())?;
            entry.timer_generation.fetch_add(1, Ordering::AcqRel);
            Some(entry.clone())
        });
        if let Some(entry) = stopping {
            entry.run.interrupt();
        }
    }
    let entry = match (event.outcome, captured(event)) {
        ("first_callback", Some(request)) => {
            begin_live(app, &dictations, request);
            None
        }
        ("segment_closed" | "artifact_created", Some(request)) => {
            let artifact_id = request.artifact_id.clone();
            let entry = if dictations.refused_live(&request.intent_id) {
                Err(too_many_jobs())
            } else {
                dictations.register(request, |request| {
                    dictations.native_entry(app, request, None)
                })
            };
            entry
                .inspect_err(|error| {
                    if event.outcome == "artifact_created" {
                        app.state::<DesktopAudioCapture>().reject_sealed(
                            TrustedCaptureOwner::from_window_label("overlay"),
                            artifact_id,
                            error.code == SttJobErrorCode::TooManyJobs,
                        );
                    }
                })
                .ok()
        }
        _ => None,
    };
    if event.outcome == "artifact_created" {
        if let Some(e) = &entry {
            if event.interrupted {
                e.run.interrupt();
                let expires =
                    event.sealed_at.unwrap_or_else(Instant::now) + Duration::from_secs(60);
                let runtime = app.state::<crate::services::runtime::EchoRuntime>();
                let jobs = app.state::<TranscriptionJobs>();
                if let Some(activity) = runtime
                    .hold_interruption()
                    .ok()
                    .filter(|_| expires > Instant::now() && jobs.can_recover(&e.request))
                {
                    let _ = e.interruption.set(Interruption {
                        expires,
                        token: uuid::Uuid::new_v4().to_string(),
                        _activity: activity,
                        reset: Default::default(),
                    });
                } else {
                    if let Some(job) =
                        dictations.cancel_session(&e.request.intent_id, Some(&e.request.session_id))
                    {
                        emit_retired(app, vec![job]);
                    }
                    app.state::<DesktopAudioCapture>().reject_sealed(
                        TrustedCaptureOwner::from_window_label("overlay"),
                        e.request.artifact_id.clone(),
                        true,
                    );
                    return;
                }
            } else {
                e.run.seal_preview();
            }
            e.sealed.store(true, Ordering::Release);
        }
    }
    let handle = app.clone();
    dictations.capture_deadline_event(
        event,
        crate::audio::AudioCapturePolicy::default().artifact_ttl,
        Arc::new(move |jobs| emit_retired(&handle, jobs)),
    );
    if event.outcome != "segment_closed" {
        return;
    }
    let Some(entry) = entry else { return };
    let capture = app.state::<DesktopAudioCapture>().inner().clone();
    tauri::async_runtime::spawn(async move {
        entry.snapshot(&capture).await;
    });
}

fn emit_retired(app: &AppHandle<impl tauri::Runtime>, retired: Vec<ActiveJob>) {
    for job in retired {
        if let Ok(state) = app
            .state::<crate::services::runtime::EchoRuntime>()
            .job_cancelled(job.job_sequence)
        {
            super::events::emit_state(app, &state);
        }
    }
}

impl Recovery {
    fn live(&self) -> bool {
        self.expires > Instant::now() && self.original.strong_count() > 0
    }
}
impl CaptureDictation {
    fn discard(self: &Arc<Self>) {
        let entry = self.clone();
        tauri::async_runtime::spawn_blocking(move || entry.discard_now());
    }

    fn discard_now(&self) {
        let Some(capture) = self.capture.clone() else {
            return;
        };
        let request = &self.request;
        let id = request.artifact_id.clone();
        let owner = TrustedCaptureOwner::from_window_label(&request.owner);
        if let Ok(lease) = capture.lease_artifact(owner.clone(), id.clone()) {
            let _ = capture.release_artifact(ArtifactReleaseRequest {
                owner,
                artifact_id: id,
                lease_id: lease.lease_id,
                disposition: ArtifactReleaseDisposition::Discard,
            });
        }
    }

    fn cancel(self: &Arc<Self>) {
        if !self.release() && self.sealed.load(Ordering::Acquire) {
            self.discard();
        }
        if let Some(route) = self.route.get() {
            if self.interruption.get().is_some() {
                route.activity.retire();
            }
            if let Some(engine) = &route.local {
                engine.stop();
            }
        }
        self.run.cancel();
    }

    fn bind(&self, bundle: &pipeline::LeasedArtifact) {
        if let Some(original) = &bundle.route {
            self.route.get_or_init(|| {
                let mut route = (**original).clone();
                if let Some(recovery) = &self.recovery {
                    route.activity = recovery.claim.get().expect("claimed recovery").clone();
                    route.local = route.local.map(|engine| engine.restart());
                }
                route
            });
        }
        self.run.bind_replacements(bundle.replacements.clone());
    }

    fn release_deadline(&self) -> std::sync::mpsc::Receiver<()> {
        let (cancel, timer) = std::sync::mpsc::channel();
        let mut pending = self.release_timer.lock().expect("release timer lock");
        if !self.released.load(Ordering::Acquire) {
            self.timer_generation.fetch_add(1, Ordering::AcqRel);
            *pending = Some(cancel);
        }
        timer
    }

    fn release(&self) -> bool {
        let already_released = self.released.swap(true, Ordering::AcqRel);
        self.release_timer
            .lock()
            .expect("release timer lock")
            .take();
        already_released
    }

    async fn snapshot(&self, capture: &DesktopAudioCapture) {
        let _read = self.reads.lock().await;
        if self.sealed.load(Ordering::Acquire) || self.released.load(Ordering::Acquire) {
            return;
        }
        let owner = TrustedCaptureOwner::from_window_label("overlay");
        match pipeline::read_bundle(capture, &owner, &self.request, false).await {
            Ok(bundle) => {
                if !bundle.audio.is_complete
                    && !self.sealed.load(Ordering::Acquire)
                    && !self.released.load(Ordering::Acquire)
                {
                    self.bind(&bundle);
                    let drafts = bundle.route.as_ref().and_then(|route| {
                        capture.bind_drafts(&self.request, route, &bundle.replacements)
                    });
                    if let Some(drafts) = drafts {
                        self.run.expect_drafts(drafts);
                    }
                    if let Err(error) = self.run.submit(&bundle.audio) {
                        self.run.fail(error);
                    }
                }
                let _ =
                    release_snapshot(capture.clone(), owner, &self.request, bundle.lease_id).await;
            }
            Err(error) if !self.sealed.load(Ordering::Acquire) => self.run.fail(error),
            Err(_) => {}
        }
    }
}

async fn release_snapshot(
    capture: DesktopAudioCapture,
    owner: TrustedCaptureOwner,
    request: &JobRequest,
    lease_id: String,
) -> Result<(), SttJobError> {
    let artifact_id = request.artifact_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        capture
            .release_artifact(ArtifactReleaseRequest {
                owner,
                artifact_id,
                lease_id,
                disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
            })
            .map_err(artifact_error)
    })
    .await
    .map_err(|_| artifact_unavailable())?
}

pub(super) async fn execute(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    request: TranscribeArtifactRequest,
) -> Result<TranscribeArtifactResult, SttJobError> {
    match app
        .state::<CaptureDictations>()
        .lookup(owner, &request, None)
    {
        Ok(entry) => execute_entry(app, owner, entry).await,
        Err(error) if owner.as_str() == "overlay" => {
            let capture = app.state::<DesktopAudioCapture>().inner().clone();
            let stop = crate::audio::StopCapture {
                owner: owner.clone(),
                session_id: request.session_id,
                intent_id: request.intent_id,
            };
            let rejected = tauri::async_runtime::spawn_blocking(move || {
                capture.was_rejected(stop, request.artifact_id)
            })
            .await
            .unwrap_or(false);
            Err(if rejected { too_many_jobs() } else { error })
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn interrupted_action(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    request: TranscribeArtifactRequest,
    token: &str,
    action: super::InterruptionAction,
) -> Result<Option<TranscribeArtifactResult>, SttJobError> {
    let dictations = app.state::<CaptureDictations>();
    let entry = {
        let mut entries = dictations
            .entries
            .lock()
            .map_err(|_| SttJobError::invalid())?;
        let entry = entries
            .get(&request.intent_id)
            .filter(|e| {
                e.sealed.load(Ordering::Acquire)
                    && e.request.owner == owner.as_str()
                    && e.request.session_id == request.session_id
                    && e.request.artifact_id == request.artifact_id
                    && e.interruption
                        .get()
                        .is_some_and(|i| i.token == token && i.expires > Instant::now())
            })
            .cloned()
            .ok_or_else(SttJobError::invalid)?;
        if entry.release() {
            return Err(SttJobError::invalid());
        }
        if matches!(action, super::InterruptionAction::Discard) {
            entries.remove(&request.intent_id);
        } else {
            dictations.work.note(&request.session_id);
        }
        entry
    };
    if matches!(action, super::InterruptionAction::Discard) {
        entry.cancel();
        entry.discard();
        emit_retired(app, entry.run.job().into_iter().collect());
        return Ok(None);
    }
    {
        let _read = entry.reads.lock().await;
        if !dictations
            .entries
            .lock()
            .map_err(|_| SttJobError::invalid())?
            .get(&entry.request.intent_id)
            .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            entry.discard();
            return Err(job_canceled());
        }
        entry
            .run
            .resume(entry.interruption.get().and_then(|i| i.reset.get()));
    }
    finish_entry(app, owner, entry).await.map(Some)
}

pub(super) async fn recover(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    request: TranscribeArtifactRequest,
    token: &str,
    dismiss: bool,
) -> Result<Option<TranscribeArtifactResult>, SttJobError> {
    let dictations = app.state::<CaptureDictations>();
    let entry = dictations.lookup(owner, &request, Some(token))?;
    let recovery = entry.recovery.as_ref().ok_or_else(SttJobError::invalid)?;
    if dismiss {
        if !recovery.live() || entry.release() {
            return Err(SttJobError::invalid());
        }
        dictations.retire(&entry);
        entry.discard();
        Ok(None)
    } else {
        let models = app.state::<Arc<crate::services::local_models::LocalModels>>();
        dictations.work.note(&entry.request.session_id);
        let claim = models.engine.admit(Some(recovery.epoch))?;
        recovery
            .claim
            .set(claim)
            .map_err(|_| SttJobError::invalid())?;
        execute_entry(app, owner, entry).await.map(Some)
    }
}

async fn execute_entry(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    entry: Arc<CaptureDictation>,
) -> Result<TranscribeArtifactResult, SttJobError> {
    let dictations = app.state::<CaptureDictations>();
    {
        let _read = entry.reads.lock().await;
        let entries = dictations
            .entries
            .lock()
            .map_err(|_| SttJobError::invalid())?;
        if !entries
            .get(&entry.request.intent_id)
            .is_some_and(|e| Arc::ptr_eq(e, &entry))
            || entry.interruption.get().is_some()
            || entry.recovery.as_ref().is_some_and(|r| !r.live())
            || entry.release()
        {
            return Err(SttJobError::invalid());
        }
        if entry.recovery.is_some() {
            app.state::<TranscriptionJobs>()
                .claim_local(&entry.request)?;
        }
    }
    finish_entry(app, owner, entry).await
}

async fn finish_entry(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    entry: Arc<CaptureDictation>,
) -> Result<TranscribeArtifactResult, SttJobError> {
    let dictations = app.state::<CaptureDictations>();
    let mut pending = None;
    let mut outcome = execute_released(app, owner, &entry, &mut pending).await;
    let mut entries = dictations
        .entries
        .lock()
        .map_err(|_| SttJobError::invalid())?;
    if !entries
        .get(&entry.request.intent_id)
        .is_some_and(|e| Arc::ptr_eq(e, &entry))
    {
        drop(entries);
        if pending.is_some() {
            entry.discard();
        }
        return Err(job_canceled());
    }
    entries.remove(&entry.request.intent_id);
    if let Err(error) = &mut outcome {
        if let Some(recovery) = pending {
            if error.code == SttJobErrorCode::LocalFailed && recovery.live() {
                error.recovery = Some(LocalRecovery {
                    destination_epoch: recovery.epoch,
                    token: recovery.token.clone(),
                    expires_in_ms: recovery
                        .expires
                        .saturating_duration_since(Instant::now())
                        .as_millis() as u64,
                    fallback: recovery.fallback,
                });
                let next = dictations.native_entry(app, entry.request.clone(), Some(recovery));
                entries.insert(entry.request.intent_id.clone(), next);
                drop(entries);
                dictations.arm_release_deadline(
                    &entry.request.artifact_id,
                    Duration::from_secs(60),
                    Arc::new(|_| {}),
                );
                if let Some(route) = entry.route.get() {
                    route.activity.retire();
                }
            } else {
                drop(entries);
                entry.discard();
            }
        }
    }
    outcome
}

async fn execute_released(
    app: &AppHandle<impl tauri::Runtime>,
    owner: &TrustedCaptureOwner,
    entry: &CaptureDictation,
    pending: &mut Option<Recovery>,
) -> Result<TranscribeArtifactResult, SttJobError> {
    let capture = app.state::<DesktopAudioCapture>().inner().clone();
    let mut bundle = match pipeline::read_bundle(&capture, owner, &entry.request, true).await {
        Ok(bundle) => bundle,
        Err(error) => {
            entry.run.fail(error.clone());
            return match entry.run.job() {
                Some(job) => {
                    pipeline::finish_failure(app, &app.state::<TranscriptionJobs>(), &job, error)
                }
                None => Err(error),
            };
        }
    };
    entry.bind(&bundle);
    let audio = bundle.audio.clone();
    let result = maintain_lease(
        entry.run.release(&audio),
        &capture,
        owner,
        &entry.request,
        &mut bundle,
        std::time::Duration::from_secs(20),
    )
    .await;
    if let Err(error) = &result {
        entry.run.fail(error.clone());
    }
    let jobs = app.state::<TranscriptionJobs>();
    match result {
        Ok((job, result)) => {
            pipeline::finish_transcription(
                &TranscriptionContext {
                    app,
                    jobs: &jobs,
                    capture: &capture,
                    owner,
                },
                job,
                bundle,
                Ok(result),
            )
            .await
        }
        Err(error)
            if error.code == SttJobErrorCode::LocalFailed
                && match error.fallback {
                    Some(reason) => reason == Failure::Failed && entry.recovery.is_none(),
                    None => bundle.route.as_ref().is_some_and(|r| r.local.is_some()),
                } =>
        {
            let job = entry.run.job().ok_or_else(SttJobError::invalid)?;
            if let Some(engine) = &job.settings.local {
                engine.stop();
            }
            let original = Arc::downgrade(bundle.route.as_ref().ok_or_else(SttJobError::invalid)?);
            if release_snapshot(
                capture.clone(),
                owner.clone(),
                &entry.request,
                bundle.lease_id,
            )
            .await
            .is_ok()
            {
                *pending = Some(Recovery {
                    epoch: job.settings.activity.epoch,
                    claim: OnceLock::new(),
                    original,
                    token: uuid::Uuid::new_v4().to_string(),
                    expires: Instant::now() + Duration::from_secs(60),
                    fallback: error.fallback.is_some(),
                });
            }
            pipeline::finish_failure(app, &jobs, &job, error)
        }
        Err(error) => match entry.run.job() {
            Some(job) => {
                pipeline::finish_transcription(
                    &TranscriptionContext {
                        app,
                        jobs: &jobs,
                        capture: &capture,
                        owner,
                    },
                    job,
                    bundle,
                    Err(error),
                )
                .await
            }
            None => {
                let artifact_id = entry.request.artifact_id.clone();
                let owner = owner.clone();
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    capture.release_artifact(ArtifactReleaseRequest {
                        owner,
                        artifact_id,
                        lease_id: bundle.lease_id,
                        disposition: ArtifactReleaseDisposition::Discard,
                    })
                })
                .await;
                Err(error)
            }
        },
    }
}

pub(super) async fn maintain_lease<F, T>(
    completion: F,
    capture: &DesktopAudioCapture,
    owner: &TrustedCaptureOwner,
    request: &JobRequest,
    bundle: &mut pipeline::LeasedArtifact,
    interval: std::time::Duration,
) -> Result<T, SttJobError>
where
    F: Future<Output = Result<T, SttJobError>>,
{
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let (tick, mut ticks) = tauri::async_runtime::channel(1);
    // Dropping stop also retires the timer if the command future is abandoned.
    let clock = tauri::async_runtime::spawn_blocking(move || {
        while matches!(
            stopped.recv_timeout(interval),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = tick.try_send(());
        }
    });
    let mut finished = Box::pin(completion);
    let result = loop {
        let mut tick = Box::pin(ticks.recv());
        let completion = std::future::poll_fn(|context| {
            if let std::task::Poll::Ready(result) = finished.as_mut().poll(context) {
                return std::task::Poll::Ready(Some(result));
            }
            tick.as_mut().poll(context).map(|_| None)
        })
        .await;
        if let Some(result) = completion {
            break result;
        }
        let capture = capture.clone();
        let owner = owner.clone();
        let artifact_id = request.artifact_id.clone();
        let previous_lease = bundle.lease_id.clone();
        let renewed = tauri::async_runtime::spawn_blocking(move || {
            let lease = capture
                .lease_artifact(owner.clone(), artifact_id.clone())
                .map_err(artifact_error)?;
            let _ = capture.release_artifact(ArtifactReleaseRequest {
                owner,
                artifact_id,
                lease_id: previous_lease,
                disposition: ArtifactReleaseDisposition::RetainUntilIdleExpiry,
            });
            Ok::<_, SttJobError>(lease.lease_id)
        })
        .await
        .map_err(|_| artifact_unavailable())
        .and_then(|result| result);
        match renewed {
            Ok(lease_id) => bundle.lease_id = lease_id,
            Err(error) => break Err(error),
        }
    };
    drop(stop);
    let _ = clock.await;
    result
}

#[cfg(test)]
#[path = "segments_tests/mod.rs"]
mod tests;
