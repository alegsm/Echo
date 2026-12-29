//! Keep AX and COM objects on their own short-lived thread. An unresponsive
//! provider cannot delay capture or accumulate additional observer threads.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::RepeatFocus;
#[cfg(target_os = "macos")]
pub(super) use macos::{Observation, State};

/// How long the observer of a new gesture waits for the one before it.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const HANDOFF: std::time::Duration = std::time::Duration::from_millis(300);

#[cfg(not(target_os = "macos"))]
use crate::services::repeat_paste::{Outcome, Verification};
#[cfg(not(target_os = "macos"))]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, OnceLock,
};
#[cfg(not(target_os = "macos"))]
use std::time::{Duration, Instant};

#[cfg(not(target_os = "macos"))]
type Reply = mpsc::Receiver<bool>;
#[cfg(not(target_os = "macos"))]
pub(crate) struct RepeatFocus {
    paste: bool,
    /// When the field of the first press was bound.
    ready: Arc<OnceLock<Instant>>,
    changed: Arc<AtomicBool>,
    check: mpsc::Sender<mpsc::SyncSender<bool>>,
    second: Option<Reply>,
}

#[cfg(not(target_os = "macos"))]
impl RepeatFocus {
    pub(crate) fn start(deadline: Instant, live: Arc<AtomicBool>) -> Self {
        let (check, requests) = mpsc::channel::<mpsc::SyncSender<bool>>();
        let ready = Arc::<OnceLock<Instant>>::default();
        let changed = Arc::new(AtomicBool::new(false));
        let focus = Self {
            paste: !cfg!(target_os = "linux"),
            ready: ready.clone(),
            changed: changed.clone(),
            check,
            second: None,
        };
        #[cfg(target_os = "windows")]
        {
            static IN_USE: AtomicBool = AtomicBool::new(false);
            struct Permit;
            impl Drop for Permit {
                fn drop(&mut self) {
                    IN_USE.store(false, Ordering::Release);
                }
            }
            let _ = std::thread::Builder::new()
                .name("repeat-focus".into())
                .spawn(move || {
                    // The older observer lets go once its gesture is over. The gesture that waits
                    // is over as well when a newer one replaces it, so only one ever waits.
                    let until = Instant::now() + HANDOFF;
                    while IN_USE.swap(true, Ordering::AcqRel) {
                        if !live.load(Ordering::Acquire) || Instant::now() >= until {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let _permit = Permit;
                    let Some(observer) =
                        super::selected_platform::focus::Observer::start(changed.clone())
                    else {
                        return;
                    };
                    let _ = ready.set(Instant::now());
                    while live.load(Ordering::Acquire)
                        && !changed.load(Ordering::Acquire)
                        && Instant::now() < deadline
                    {
                        observer.pump();
                        match requests.recv_timeout(Duration::from_millis(5)) {
                            Ok(reply) => {
                                let ok = observer.matches();
                                observer.pump();
                                let _ = reply.send(ok && !changed.load(Ordering::Acquire));
                                if !ok {
                                    break;
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    changed.store(true, Ordering::Release);
                });
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (deadline, live, requests);
        focus
    }

    #[cfg(test)]
    pub(crate) fn simulated(
        paste: bool,
        ready: bool,
        mut verify: impl FnMut() -> bool + Send + 'static,
    ) -> Self {
        let (check, requests) = mpsc::channel::<mpsc::SyncSender<bool>>();
        std::thread::spawn(move || {
            for reply in requests {
                let _ = reply.send(verify());
            }
        });
        let bound = Arc::<OnceLock<Instant>>::default();
        if ready {
            let _ = bound.set(Instant::now());
        }
        Self {
            paste,
            ready: bound,
            changed: Arc::default(),
            check,
            second: None,
        }
    }

    pub(crate) fn paste(&self) -> bool {
        self.paste
    }

    pub(crate) fn unchanged(&self) -> bool {
        !self.changed.load(Ordering::Acquire)
    }

    fn request(&self) -> Result<Reply, Outcome> {
        if !self.unchanged() {
            return Err(Outcome::TargetUnavailable);
        }
        let (send, reply) = mpsc::sync_channel(1);
        self.check
            .send(send)
            .map_err(|_| Outcome::TargetUnavailable)?;
        Ok(reply)
    }

    fn wait(reply: Reply) -> Result<(), Outcome> {
        match reply.recv_timeout(Duration::from_millis(300)) {
            Ok(true) => Ok(()),
            _ => Err(Outcome::TargetUnavailable),
        }
    }

    /// The second press went down at `edge`, which may be a while ago. A field that was bound only
    /// after that does not count.
    pub(crate) fn second_press(&mut self, edge: Instant) -> Result<(), Outcome> {
        if self.paste {
            if self.ready.get().is_none_or(|at| *at > edge) {
                return Err(Outcome::TargetUnavailable);
            }
            self.second = Some(self.request()?);
        }
        Ok(())
    }
    pub(crate) fn confirm_second(&mut self) -> Result<(), Outcome> {
        if let Some(reply) = self.second.take() {
            Self::wait(reply)?;
        }
        Ok(())
    }
    pub(crate) fn verify(&self, _: Verification) -> Result<(), Outcome> {
        if !self.paste {
            return Ok(());
        }
        Self::wait(self.request()?)
    }
}
