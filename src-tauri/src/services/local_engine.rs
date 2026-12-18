//! One bounded worker owns the descriptor, child and both pipe ends.
//! Dropping or cancelling a session only signals it. Reaping is off the actor.
use super::dictation::{DispatchGate, SttJobError, SttJobErrorCode, SttJobStage};
use super::local_models::Reservation;
use crate::storage::LocalStages;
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
    pub state: &'static str,
    pub idle_generation: Option<u64>,
    pub footprint_bytes: Option<u64>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            sequence: 0,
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

pub(crate) fn failed() -> SttJobError {
    SttJobError::new(
        SttJobErrorCode::LocalFailed,
        SttJobStage::Local,
        false,
        "Local transcription failed.",
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
enum Request {
    Finish(tokio::sync::oneshot::Sender<()>),
    Run(Run),
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct Run {
    audio: Arc<[u8]>,
    live: DispatchGate,
    reply: tokio::sync::oneshot::Sender<String>,
}

pub(crate) struct Engine {
    reservation: Reservation,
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
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (requests, rx) =
            std::sync::mpsc::sync_channel(super::transcription_jobs::MAX_ACTIVE_JOBS);
        let engine = Arc::new(Self {
            reservation,
            stopped: Arc::default(),

            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            requests,
            stages: Arc::default(),
        });
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        process::start(&engine, rx);

        engine
    }
    pub(crate) fn restart(&self) -> Arc<Self> {
        Self::start(self.reservation.clone())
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
    pub(crate) async fn run(
        &self,
        audio: Arc<[u8]>,
        live: DispatchGate,
    ) -> Result<String, SttJobError> {
        if !live() {
            return Err(super::transcription_jobs::job_canceled());
        }

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            drop(audio);
            Err(failed())
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.request(|reply| Request::Run(Run { audio, live, reply }))
                .await
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}
