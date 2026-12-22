//! Keep AX and COM objects on their own short-lived thread. An unresponsive
//! provider cannot delay capture or accumulate additional observer threads.
use crate::services::repeat_paste::Outcome;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

type Reply = mpsc::Receiver<bool>;
pub(crate) struct RepeatFocus {
    paste: bool,
    ready: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    check: mpsc::Sender<mpsc::SyncSender<bool>>,
    second: Option<Reply>,
}

impl RepeatFocus {
    pub(crate) fn start(deadline: Instant, live: Arc<AtomicBool>) -> Self {
        let (check, requests) = mpsc::channel::<mpsc::SyncSender<bool>>();
        let ready = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(AtomicBool::new(false));
        let focus = Self {
            paste: !cfg!(target_os = "linux"),
            ready: ready.clone(),
            changed: changed.clone(),
            check,
            second: None,
        };
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            static IN_USE: AtomicBool = AtomicBool::new(false);
            struct Permit;
            impl Drop for Permit {
                fn drop(&mut self) {
                    IN_USE.store(false, Ordering::Release);
                }
            }
            if IN_USE.swap(true, Ordering::AcqRel) {
                return focus;
            }
            let permit = Permit;
            let _ = std::thread::Builder::new()
                .name("repeat-focus".into())
                .spawn(move || {
                    let _permit = permit;
                    let Some(observer) =
                        super::selected_platform::focus::Observer::start(changed.clone())
                    else {
                        return;
                    };
                    ready.store(true, Ordering::Release);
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
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
        Self {
            paste,
            ready: Arc::new(AtomicBool::new(ready)),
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
        if !self.ready.load(Ordering::Acquire) || !self.unchanged() {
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

    pub(crate) fn second_press(&mut self) -> Result<(), Outcome> {
        if self.paste {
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
    pub(crate) fn verify(&self) -> Result<(), Outcome> {
        if !self.paste {
            return Ok(());
        }
        Self::wait(self.request()?)
    }
}
