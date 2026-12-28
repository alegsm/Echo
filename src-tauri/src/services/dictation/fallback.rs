//! The local run that finishes a Hosted recording after its provider failed.
use super::*;
use crate::services::local_engine::Engine;

/// Why the local fallback started.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Trigger {
    MissingKey,
    KeyRejected,
    RequestFailed,
    Timeout,
    InvalidResponse,
}

impl Trigger {
    const fn as_str(self) -> &'static str {
        match self {
            Self::MissingKey => "missing_key",
            Self::KeyRejected => "key_rejected",
            Self::RequestFailed => "request_failed",
            Self::Timeout => "timeout",
            Self::InvalidResponse => "invalid_response",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Start {
    Automatic(Trigger),
    /// The user asked again after the first local run failed.
    Retry,
}

/// Why the local fallback produced no text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    /// The chosen model or its language is not installed any more.
    Unavailable,
    /// The model was there and its run failed.
    Failed,
}

/// What the overlay is told while the fallback replaces the provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stage {
    /// The provider failed. The recording may still be running.
    Pending,
    Running,
}

impl Stage {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "fallback_pending",
            Self::Running => "fallback_running",
        }
    }
}

pub(crate) type Opening = Pin<Box<dyn Future<Output = Option<Arc<Engine>>> + Send>>;
/// Checks again that the chosen model is installed and starts its engine. The gate closes when
/// the dictation ends first.
pub(crate) type Open =
    Arc<dyn Fn(crate::storage::HostedFallback, DispatchGate) -> Opening + Send + Sync>;

pub(crate) type Notify = Arc<dyn Fn(&ActiveJob, Stage) + Send + Sync>;

/// What a Hosted recording needs from the app to finish locally.
pub(crate) struct Fallback {
    pub open: Open,
    pub notify: Notify,
}

/// The failures of a provider request that the local model may answer. Every code is listed, so
/// a new one does not compile until someone decides about it.
pub(crate) const fn trigger(code: SttJobErrorCode) -> Option<Trigger> {
    use SttJobErrorCode::*;
    match code {
        MissingProviderKey => Some(Trigger::MissingKey),
        ProviderCredentialRejected => Some(Trigger::KeyRejected),
        ProviderFailed => Some(Trigger::RequestFailed),
        ProviderTimeout => Some(Trigger::Timeout),
        ProviderInvalidResponse => Some(Trigger::InvalidResponse),
        InvalidJob
        | JobCanceled
        | TooManyJobs
        | UnsupportedProvider
        | HostedModelRequired
        | CredentialUnavailable
        | ArtifactNotFound
        | ArtifactExpired
        | ArtifactBusy
        | InvalidAudio
        | ProviderEmptyTranscript
        | ProviderLowConfidence
        | ProviderSilence
        | LocalFailed
        | HistoryWriteFailed => None,
    }
}

fn failed(reason: Failure) -> SttJobError {
    SttJobError {
        fallback: Some(reason),
        ..crate::services::local_engine::failed()
    }
}

const fn model_id(model: crate::storage::LocalModel) -> &'static str {
    use crate::storage::{LocalModel, APPLE_MODEL, LOCAL_MODEL, LOCAL_MODEL_Q8};
    match model {
        LocalModel::Parakeet => LOCAL_MODEL,
        LocalModel::ParakeetQ8 => LOCAL_MODEL_Q8,
        LocalModel::AppleSpeech => APPLE_MODEL,
    }
}

/// Writes one line about an automatic attempt when it ends, also when it is abandoned. Every
/// word in it comes from a closed list.
struct Record {
    mode: &'static str,
    hosted: &'static str,
    local: &'static str,
    trigger: Trigger,
    outcome: &'static str,
}

impl Record {
    fn new(job: &ActiveJob, start: Start, live: bool) -> Option<Self> {
        let Start::Automatic(trigger) = start else {
            return None;
        };
        let settings = &job.settings;
        if !settings.diagnostics {
            return None;
        }
        Some(Self {
            mode: if live { "live" } else { "regular" },
            hosted: settings.provider_id?.as_str(),
            local: model_id(settings.fallback.as_ref()?.model),
            trigger,
            outcome: "canceled",
        })
    }

    fn settle<T>(&mut self, result: &Result<T, SttJobError>) {
        self.outcome = match result {
            Ok(_) => "completed",
            Err(error) => match (error.fallback, error.code) {
                (Some(Failure::Unavailable), _) => "unavailable",
                (Some(Failure::Failed), _) => "failed",
                (None, SttJobErrorCode::InvalidAudio) => "no_speech",
                (None, _) => "canceled",
            },
        };
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        log::info!(
            "hosted_fallback mode={} hosted={} local={} trigger={} outcome={}",
            self.mode,
            self.hosted,
            self.local,
            self.trigger.as_str(),
            self.outcome
        );
    }
}

impl SegmentedDictation {
    /// Starts over with the local model after the first local run failed. The provider stays out.
    pub(crate) fn retry_fallback(&self) {
        let mut state = self.state.lock().expect("dictation state lock");
        state.fallback = Some(Start::Retry);
        state.accepted = None;
        self.provider.retire();
    }

    pub(super) fn fell_back(&self) -> bool {
        let state = self.state.lock().expect("dictation state lock");
        state.fallback.is_some()
    }

    /// Moves the recording to the local model when `result` is a failure it may answer. The
    /// caller holds the state, so of failures that arrive together only the first counts.
    /// Answers whether the provider is out, and `result` with it.
    pub(super) fn replace_provider(
        &self,
        job: &ActiveJob,
        state: &mut SegmentState,
        result: &Option<Result<TranscriptionResult, SttJobError>>,
    ) -> bool {
        if let Some(Err(error)) = result {
            let live =
                Self::accepts_dispatch(state) && matches!(self.jobs.is_cancelled(job), Ok(false));
            if let Some(trigger) = trigger(error.code).filter(|_| live) {
                self.latch(job, state, trigger);
            }
        }
        state.fallback.is_some()
    }

    /// Text whose key was replaced or removed meanwhile is not kept.
    pub(super) fn check_final_key(&self, state: &mut SegmentState) {
        let Some(job) = state.job.clone() else {
            return;
        };
        if job.settings.has_fallback()
            && Self::accepts_dispatch(state)
            && !self.provider.key_is_current()
        {
            self.latch(&job, state, Trigger::MissingKey);
        }
    }

    /// Ends every provider request, open or waiting, and forgets what the provider answered.
    /// Capture goes on, and the job stays the same.
    fn latch(&self, job: &ActiveJob, state: &mut SegmentState, trigger: Trigger) {
        state.fallback = Some(Start::Automatic(trigger));
        state.accepted = None;
        self.jobs.outlive_newer(job);
        state.results.clear();
        state.failures.clear();
        state.repairs.clear();
        state.preview = Transcript::default();
        state.published = Published::default();
        state.release_base = None;
        state.next_published_ordinal = 0;
        state.credential_rejected = false;
        state.provider_ms = 0;
        state.live.abandon();
        Self::wake_dispatchers(state);
        self.provider.retire();
        if !state.interrupted {
            self.notify(job, Stage::Pending);
        }
    }

    fn notify(&self, job: &ActiveJob, stage: Stage) {
        if let Some(app) = self.fallback.get() {
            self.jobs.publish_if_live(job, || (app.notify)(job, stage));
        }
    }

    /// Runs a provider request until the local model replaces the provider. The request is
    /// dropped then, with its key, its capacity and whatever it would still have answered.
    pub(super) async fn until_fallback<T>(&self, request: impl Future<Output = T>) -> Option<T> {
        let mut request = Box::pin(request);
        std::future::poll_fn(|context| {
            let mut state = self.state.lock().expect("dictation state lock");
            if state.fallback.is_some() {
                return std::task::Poll::Ready(None);
            }
            Self::register_dispatcher(&mut state, context.waker());
            drop(state);
            request.as_mut().poll(context).map(Some)
        })
        .await
    }

    pub(super) async fn finish_with_fallback(
        self: &Arc<Self>,
    ) -> Result<(ActiveJob, DictationCompletion, Vec<Span>), SttJobError> {
        let (job, start, live, audio) = {
            let state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            if state.canceled {
                return Err(job_canceled());
            }
            (
                state.job.clone().ok_or_else(SttJobError::invalid)?,
                state.fallback.ok_or_else(SttJobError::invalid)?,
                state.stream.is_some(),
                state.audio.clone().ok_or_else(SttJobError::invalid)?,
            )
        };
        let mut record = Record::new(&job, start, live);
        let result = match self.run_locally(job, &audio).await {
            Ok(()) => self.assemble(),
            Err(error) => Err(error),
        };
        if let Some(record) = &mut record {
            record.settle(&result);
        }
        result
    }

    /// Gives the local model every kept piece in order, the ones the provider answered included.
    /// The pieces are the capture's own, so no audio is copied.
    async fn run_locally(
        self: &Arc<Self>,
        mut job: ActiveJob,
        audio: &NativeAudioArtifact,
    ) -> Result<(), SttJobError> {
        if audio.segments.iter().all(|piece| piece.bytes.is_none()) {
            return Err(no_speech());
        }
        self.notify(&job, Stage::Running);
        let gate: DispatchGate = {
            let (run, job) = (self.clone(), job.clone());
            Arc::new(move || {
                let state = run.state.lock().expect("dictation state lock");
                Self::accepts_chunk(&state) && matches!(run.jobs.is_cancelled(&job), Ok(false))
            })
        };
        let choice = job.settings.fallback.clone();
        let (Some(choice), Some(app)) = (choice, self.fallback.get()) else {
            return Err(failed(Failure::Unavailable));
        };
        let opening = (app.open)(choice.clone(), gate.clone());
        let Some(engine) = self.until_canceled(opening).await? else {
            return Err(failed(Failure::Unavailable));
        };
        let usage = job.settings.usage.clone();
        let settings = &mut job.settings;
        settings.local = Some(engine.clone());
        settings.language = choice.locale;
        settings.prompt = None;
        settings.keyterms.clear();
        {
            // Cancel stops the engine it finds in the job.
            let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            if !Self::accepts_chunk(&state) {
                return Err(job_canceled());
            }
            state.job = Some(job);
        }
        let reason = |error: SttJobError| match error.code {
            SttJobErrorCode::LocalFailed => failed(Failure::Failed),
            _ => error,
        };
        for piece in audio.segments.iter() {
            let Some(bytes) = &piece.bytes else {
                continue;
            };
            let (gate, purpose) = (gate.clone(), UsagePurpose::Fallback);
            let run = local_run(&engine, bytes.clone(), gate, &usage, purpose);
            let result = self.until_canceled(run).await?.map_err(reason)?;
            let mut state = self.state.lock().map_err(|_| SttJobError::invalid())?;
            state.results.insert(piece.ordinal, Arc::new(result));
        }
        self.until_canceled(engine.finish()).await?.map_err(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep: this list decides which failures spend a local run. Neither a canceled dictation nor
    // an answer without speech may ever be in it.
    #[test]
    fn five_failures_start_the_fallback_and_fifteen_never_do() {
        use SttJobErrorCode::*;
        for (code, expected) in [
            (MissingProviderKey, Some(Trigger::MissingKey)),
            (ProviderCredentialRejected, Some(Trigger::KeyRejected)),
            (ProviderFailed, Some(Trigger::RequestFailed)),
            (ProviderTimeout, Some(Trigger::Timeout)),
            (ProviderInvalidResponse, Some(Trigger::InvalidResponse)),
            (InvalidJob, None),
            (JobCanceled, None),
            (TooManyJobs, None),
            (UnsupportedProvider, None),
            (HostedModelRequired, None),
            (CredentialUnavailable, None),
            (ArtifactNotFound, None),
            (ArtifactExpired, None),
            (ArtifactBusy, None),
            (InvalidAudio, None),
            (ProviderEmptyTranscript, None),
            (ProviderLowConfidence, None),
            (ProviderSilence, None),
            (LocalFailed, None),
            (HistoryWriteFailed, None),
        ] {
            assert_eq!(trigger(code), expected, "{code:?}");
        }
    }
}
