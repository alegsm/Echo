//! One bounded worker owns the descriptor, child and both pipe ends.
//! Dropping or cancelling a session only signals it. Reaping is off the actor.
use super::dictation::{DispatchGate, SttJobError, SttJobErrorCode, SttJobStage};
use super::local_models::Reservation;
use crate::storage::LocalStages;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod process;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use process::shutdown;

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
    pub(crate) async fn finish(&self) -> Result<(), SttJobError> {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            Err(failed())
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let (reply, rx) = tokio::sync::oneshot::channel();
            self.requests
                .try_send(Request::Finish(reply))
                .map_err(|_| failed())?;
            rx.await.map_err(|_| failed())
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
            let (reply, rx) = tokio::sync::oneshot::channel();
            let request = Request::Run(Run { audio, live, reply });
            self.requests.try_send(request).map_err(|_| failed())?;
            rx.await.map_err(|_| failed())
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}
