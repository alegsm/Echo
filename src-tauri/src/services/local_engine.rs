//! One bounded worker owns the descriptor, child and both pipe ends.
//! Dropping or cancelling a session only signals it. Reaping is off the actor.
use super::dictation::{
    usage::RecordingUsage, DispatchGate, SttJobError, SttJobErrorCode, SttJobStage,
};
use super::local_models::{ModelId, Reservation};
use crate::storage::{LocalStages, UsagePurpose};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

mod admission;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod process;
pub(crate) use admission::{Activity, Supervisor};

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    pub sequence: u64,
    pub model_id: Option<ModelId>,
    pub state: &'static str,
    pub idle_generation: Option<u64>,
    pub footprint_bytes: Option<u64>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            sequence: 0,
            model_id: None,
            state: "stopped",
            idle_generation: None,
            footprint_bytes: None,
        }
    }
}

pub(crate) fn available() -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        process::executable().is_ok()
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        false
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn usable(helper: &std::path::Path) -> bool {
    process::usable(helper.to_owned()).is_ok()
}

pub(crate) fn failed() -> SttJobError {
    SttJobError::new(
        SttJobErrorCode::LocalFailed,
        SttJobStage::Local,
        false,
        "Local transcription failed.",
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) enum Request {
    Finish(tokio::sync::oneshot::Sender<()>),
    Run(Run),
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) struct Run {
    pub(super) audio: Arc<[u8]>,
    pub(super) live: DispatchGate,
    pub(super) reply: tokio::sync::oneshot::Sender<String>,
    pub(super) usage: RecordingUsage,
    pub(super) model: &'static str,
    pub(super) purpose: UsagePurpose,
}

#[derive(Clone)]
enum Backend {
    Parakeet(Reservation),
    Apple(super::apple_speech::Recognition),
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    Fake(&'static str, Answer),
}

/// What a test engine is asked. It answers in this process, so no helper or model is needed.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) enum Call<'a> {
    Run(&'a Arc<[u8]>),
    Finish,
}

/// `None` fails the call the way a lost helper does.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) type Answer = Arc<dyn Fn(Call<'_>) -> Option<String> + Send + Sync>;

pub(crate) struct Engine {
    backend: Backend,
    stopped: Arc<AtomicBool>,

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    requests: std::sync::mpsc::SyncSender<Request>,
    stages: Arc<std::sync::Mutex<LocalStages>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Local")
    }
}

impl Engine {
    pub(crate) fn start(reservation: Reservation) -> Arc<Self> {
        Self::launch(Backend::Parakeet(reservation))
    }

    pub(crate) fn apple(recognition: super::apple_speech::Recognition) -> Arc<Self> {
        Self::launch(Backend::Apple(recognition))
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn fake(model: &'static str, answer: Answer) -> Arc<Self> {
        Self::launch(Backend::Fake(model, answer))
    }

    pub(crate) fn model(&self) -> &'static str {
        match &self.backend {
            Backend::Parakeet(reservation) => match reservation.id() {
                ModelId::Q4 => crate::storage::LOCAL_MODEL,
                ModelId::Q8 => crate::storage::LOCAL_MODEL_Q8,
            },
            Backend::Apple(_) => crate::storage::APPLE_MODEL,
            #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
            Backend::Fake(model, _) => model,
        }
    }

    fn launch(backend: Backend) -> Arc<Self> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (requests, rx) =
            std::sync::mpsc::sync_channel(super::transcription_jobs::MAX_ACTIVE_JOBS);
        let engine = Arc::new(Self {
            backend,
            stopped: Arc::default(),

            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            requests,
            stages: Arc::default(),
        });
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        match &engine.backend {
            Backend::Parakeet(reservation) => process::start(&engine, reservation, rx),
            Backend::Apple(recognition) => {
                recognition.start(engine.stopped.clone(), engine.stages.clone(), rx)
            }
            #[cfg(test)]
            Backend::Fake(_, answer) => serve_fake(answer.clone(), engine.stages.clone(), rx),
        }

        engine
    }
    pub(crate) fn restart(&self) -> Arc<Self> {
        match &self.backend {
            Backend::Parakeet(model) => Self::start(model.clone()),
            Backend::Apple(recognition) => Self::apple(recognition.clone()),
            #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
            Backend::Fake(model, answer) => Self::fake(model, answer.clone()),
        }
    }
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
    pub(crate) fn stages(&self) -> LocalStages {
        *self.stages.lock().expect("local timings")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    async fn request<T>(
        &self,
        build: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> Request,
    ) -> Result<T, SttJobError> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let result = if !self.stopped.load(Ordering::Acquire)
            && self.requests.try_send(build(reply)).is_ok()
        {
            rx.await.ok()
        } else {
            None
        };
        if self.stopped.load(Ordering::Acquire) {
            return Err(super::transcription_jobs::job_canceled());
        }
        result.ok_or_else(failed)
    }
    pub(crate) async fn finish(&self) -> Result<(), SttJobError> {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            Err(failed())
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.request(Request::Finish).await
        }
    }
    /// `transcribe` for a test that measures nothing.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) async fn run(
        &self,
        audio: Arc<[u8]>,
        live: DispatchGate,
    ) -> Result<String, SttJobError> {
        self.transcribe(audio, live, Default::default(), UsagePurpose::Segment)
            .await
    }

    /// The worker notes in `usage` what it sends to the engine.
    pub(crate) async fn transcribe(
        &self,
        audio: Arc<[u8]>,
        live: DispatchGate,
        usage: RecordingUsage,
        purpose: UsagePurpose,
    ) -> Result<String, SttJobError> {
        if !live() {
            return Err(super::transcription_jobs::job_canceled());
        }

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            drop((audio, usage, purpose));
            Err(failed())
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let model = self.model();
            self.request(|reply| {
                Request::Run(Run {
                    audio,
                    live,
                    reply,
                    usage,
                    model,
                    purpose,
                })
            })
            .await
        }
    }
}
/// The stage timings a fake engine reports.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) const FAKE_STAGES: LocalStages = LocalStages {
    load_ms: Some(7.),
    run_ms: 5.,
};

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
fn serve_fake(
    answer: Answer,
    stages: Arc<std::sync::Mutex<LocalStages>>,
    requests: std::sync::mpsc::Receiver<Request>,
) {
    std::thread::spawn(move || {
        while let Ok(request) = requests.recv() {
            match request {
                Request::Run(run) => {
                    let sending = run.usage.sending();
                    if !(run.live)() {
                        continue;
                    }
                    let pcm = crate::audio::wav::pcm16_mono_data(&run.audio);
                    let sent = sending.sent(run.model, run.purpose, pcm.unwrap_or_default());
                    if let Some(text) = answer(Call::Run(&run.audio)) {
                        *stages.lock().unwrap() = FAKE_STAGES;
                        sent.succeeded();
                        let _ = run.reply.send(text);
                    }
                }
                // A finished helper session takes no more audio.
                Request::Finish(reply) => {
                    if answer(Call::Finish).is_some() {
                        let _ = reply.send(());
                    }
                    return;
                }
            }
        }
    });
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}
