use crate::platform::macos::focus::{Observer, Reason};
use crate::services::repeat_paste::{Outcome, Verification};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const CHECK_BUDGET: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Bind,
    Initial,
    Observe,
    Second,
    Verify(Verification),
}

#[derive(Default)]
pub(in crate::platform) struct State {
    /// When the field of the first press was bound.
    bound: OnceLock<Instant>,
    failure: OnceLock<(Stage, Reason)>,
}

impl State {
    fn fail(&self, stage: Stage, reason: Reason) -> Outcome {
        let _ = self.failure.set((stage, reason));
        Outcome::TargetUnavailable
    }

    pub(in crate::platform) fn changed(&self, reason: Reason) {
        self.fail(Stage::Observe, reason);
    }

    fn unchanged(&self) -> bool {
        self.failure.get().is_none()
    }
}

// The worker owns all native references, including through the initial check.
pub(in crate::platform) trait Observation {
    fn validate(&self) -> Result<(), Reason>;
    fn recheck(&self) -> Result<(), Reason>;
    fn pump(&self);
}

struct Request {
    stage: Stage,
    deadline: Instant,
    reply: mpsc::SyncSender<Instant>,
}

struct Reply {
    stage: Stage,
    deadline: Instant,
    completed: mpsc::Receiver<Instant>,
}

pub(crate) struct RepeatFocus {
    state: Arc<State>,
    check: mpsc::Sender<Request>,
    second: Option<Reply>,
    paste: bool,
}

struct Permit(&'static AtomicBool);
impl Permit {
    /// Waits for the observer of an older gesture, which lets go once that gesture is over. The
    /// gesture that waits is over as well when a newer one replaces it, so only one ever waits.
    fn take_over(in_use: &'static AtomicBool, live: &AtomicBool) -> Option<Self> {
        let until = Instant::now() + super::HANDOFF;
        while in_use.swap(true, Ordering::AcqRel) {
            if !live.load(Ordering::Acquire) || Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Some(Self(in_use))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RepeatFocus {
    pub(crate) fn start(deadline: Instant, live: Arc<AtomicBool>) -> Self {
        static IN_USE: AtomicBool = AtomicBool::new(false);
        Self::start_with(deadline, live, &IN_USE, Observer::start)
    }

    fn channel() -> (Self, mpsc::Receiver<Request>) {
        let (check, requests) = mpsc::channel();
        (
            Self {
                state: Arc::default(),
                check,
                second: None,
                paste: true,
            },
            requests,
        )
    }

    fn start_with<O: Observation>(
        deadline: Instant,
        live: Arc<AtomicBool>,
        in_use: &'static AtomicBool,
        bind: impl FnOnce(Arc<State>) -> Result<O, Reason> + Send + 'static,
    ) -> Self {
        let (focus, requests) = Self::channel();
        let state = focus.state.clone();
        if std::thread::Builder::new()
            .name("repeat-focus".into())
            .spawn(move || {
                let Some(_permit) = Permit::take_over(in_use, &live) else {
                    state.fail(Stage::Bind, Reason::WorkerBusy);
                    return;
                };
                let observer = match bind(state.clone()) {
                    Ok(observer) => observer,
                    Err(reason) => {
                        state.fail(Stage::Bind, reason);
                        return;
                    }
                };
                observe(&state, observer, requests, deadline, &live);
            })
            .is_err()
        {
            focus.state.fail(Stage::Bind, Reason::WorkerSpawn);
        }
        focus
    }

    pub(crate) fn paste(&self) -> bool {
        self.paste
    }

    pub(crate) fn unchanged(&self) -> bool {
        self.state.unchanged()
    }

    fn request(&self, stage: Stage) -> Result<Reply, Outcome> {
        let deadline = Instant::now() + CHECK_BUDGET;
        if !self.unchanged() {
            return Err(Outcome::TargetUnavailable);
        }
        let (reply, completed) = mpsc::sync_channel(1);
        self.check
            .send(Request {
                stage,
                deadline,
                reply,
            })
            .map_err(|_| self.state.fail(stage, Reason::Disconnected))?;
        Ok(Reply {
            stage,
            deadline,
            completed,
        })
    }

    fn wait(&self, reply: Reply) -> Result<(), Outcome> {
        let remaining = reply.deadline.saturating_duration_since(Instant::now());
        match reply.completed.recv_timeout(remaining) {
            Ok(at) if at <= reply.deadline && self.unchanged() => Ok(()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(self.state.fail(reply.stage, Reason::Disconnected))
            }
            _ => Err(self.state.fail(reply.stage, Reason::Timeout)),
        }
    }

    /// The second press went down at `edge`, which may be a while ago.
    pub(crate) fn second_press(&mut self, edge: Instant) {
        // Never wait for a bind or let one that finishes later rescue this edge.
        if !self.paste {
            return;
        }
        if self.state.bound.get().is_none_or(|at| *at > edge) {
            self.state.fail(Stage::Second, Reason::Unbound);
        } else {
            self.second = self.request(Stage::Second).ok();
        }
    }

    pub(crate) fn queued(&self) -> bool {
        !self.paste() || self.second.is_some()
    }

    pub(crate) fn confirm_second(&mut self) -> Result<(), Outcome> {
        if !self.paste() {
            return Ok(());
        }
        let reply = self.second.take().ok_or(Outcome::TargetUnavailable)?;
        self.wait(reply)
    }

    pub(crate) fn verify(&self, check: Verification) -> Result<(), Outcome> {
        if !self.paste() {
            return Ok(());
        }
        self.wait(self.request(Stage::Verify(check))?)
    }

    pub(crate) fn report(
        &self,
        result: Result<Outcome, Outcome>,
        warn: impl FnOnce(std::fmt::Arguments<'_>),
    ) {
        if result == Err(Outcome::TargetUnavailable) {
            if let Some((stage, reason)) = self.state.failure.get() {
                warn(format_args!(
                    "repeat_focus stage={stage:?} reason={reason:?}"
                ));
            }
        }
    }
}

fn observe(
    state: &State,
    observer: impl Observation,
    requests: mpsc::Receiver<Request>,
    deadline: Instant,
    live: &AtomicBool,
) {
    if !state.unchanged() || !live.load(Ordering::Acquire) {
        return;
    }
    let _ = state.bound.set(Instant::now());
    if let Err(reason) = observer.validate() {
        state.fail(Stage::Initial, reason);
        return;
    }
    while live.load(Ordering::Acquire) {
        observer.pump();
        if !state.unchanged() {
            return;
        }
        if Instant::now() >= deadline {
            state.fail(Stage::Observe, Reason::Timeout);
            return;
        }
        let request = match requests.recv_timeout(Duration::from_millis(5)) {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        };
        if Instant::now() > request.deadline {
            state.fail(request.stage, Reason::Timeout);
            return;
        }
        if let Err(reason) = observer.recheck() {
            state.fail(request.stage, reason);
            return;
        }
        observer.pump();
        let completed = Instant::now();
        if completed > request.deadline || completed >= deadline {
            state.fail(request.stage, Reason::Timeout);
            return;
        }
        if !state.unchanged()
            || !live.load(Ordering::Acquire)
            || request.reply.send(completed).is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
