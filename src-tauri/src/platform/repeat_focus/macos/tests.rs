use super::*;
use crate::platform::macos::focus::{tests::BoundEditor, Gate};

struct Gated {
    target: BoundEditor,
    started: mpsc::Sender<()>,
    validation: mpsc::Receiver<&'static str>,
    notification: Option<(Arc<State>, Reason)>,
}

impl Observation for Gated {
    fn validate(&self) -> Result<(), Reason> {
        self.started.send(()).unwrap();
        self.target.validate(self.validation.recv().unwrap())
    }
    fn recheck(&self) -> Result<(), Reason> {
        self.target.recheck("")
    }
    fn pump(&self) {
        if let Some((state, reason)) = &self.notification {
            state.changed(*reason);
        }
    }
}

impl RepeatFocus {
    pub(crate) fn pending_metadata(
        deadline: Instant,
        live: Arc<AtomicBool>,
        in_use: &'static AtomicBool,
    ) -> (Self, mpsc::Sender<&'static str>) {
        let (started, bound) = mpsc::channel();
        let (finish, validation) = mpsc::channel();
        let focus = Self::start_with(deadline, live, in_use, move |_| {
            Ok(Gated {
                target: BoundEditor::bind(),
                started,
                validation,
                notification: None,
            })
        });
        bound.recv().unwrap();
        (focus, finish)
    }

    pub(crate) fn simulated(
        paste: bool,
        ready: bool,
        mut verify: impl FnMut() -> bool + Send + 'static,
    ) -> Self {
        let (mut focus, requests) = Self::channel();
        focus.paste = paste;
        if ready {
            let _ = focus.state.bound.set(Instant::now());
        }
        let worker = focus.state.clone();
        std::thread::spawn(move || {
            for request in requests {
                if !verify() {
                    worker.fail(request.stage, Reason::FieldChanged);
                    return;
                }
                let _ = request.reply.send(Instant::now());
            }
        });
        focus
    }

    pub(crate) fn simulate_switch(&self) -> impl Fn() + 'static {
        let state = self.state.clone();
        move || state.changed(Reason::FieldNotification)
    }
}

fn live() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(true))
}
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

#[test]
fn repeat_focus_queues_second_press_while_bound_metadata_is_pending() {
    static IN_USE: AtomicBool = AtomicBool::new(false);
    let (mut focus, finish) = RepeatFocus::pending_metadata(deadline(), live(), &IN_USE);
    let mut busy =
        RepeatFocus::start_with::<Gated>(deadline(), live(), &IN_USE, |_| unreachable!());
    busy.state.failure.wait();
    busy.second_press(Instant::now());
    assert_eq!(busy.confirm_second(), Err(Outcome::TargetUnavailable));
    assert_eq!(
        busy.state.failure.get(),
        Some(&(Stage::Bind, Reason::WorkerBusy))
    );
    focus.second_press(Instant::now());
    finish.send("").unwrap();
    assert_eq!(focus.confirm_second(), Ok(()));
    assert_eq!(focus.verify(Verification::Publication), Ok(()));
    assert_eq!(focus.verify(Verification::Dispatch), Ok(()));
}

// Keep: a fresh gesture binds the field of its own first press, also when the observer of the last
// gesture has not let go yet. A second press that went down before that has no field, however late
// it is looked at.
#[test]
fn repeat_focus_hands_the_observer_over_to_the_next_gesture() {
    static PERMITS: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
    for (permit, is_early) in PERMITS.iter().zip([false, true]) {
        let older = live();
        let (_older, finish) = RepeatFocus::pending_metadata(deadline(), older.clone(), permit);
        let (send, bound) = mpsc::channel();
        let (go_on, validation) = mpsc::channel();
        let mut fresh = RepeatFocus::start_with(deadline(), live(), permit, move |_| {
            Ok(Gated {
                target: BoundEditor::bind(),
                started: send,
                validation,
                notification: None,
            })
        });
        assert!(bound.try_recv().is_err(), "two observers at once");
        let early = Instant::now();
        older.store(false, Ordering::Release);
        finish.send("").unwrap();
        bound.recv().unwrap();
        fresh.second_press(if is_early { early } else { Instant::now() });
        go_on.send("").unwrap();
        let expected = if is_early {
            Err(Outcome::TargetUnavailable)
        } else {
            Ok(())
        };
        assert_eq!(fresh.confirm_second(), expected);
        let failure = is_early.then_some((Stage::Second, Reason::Unbound));
        assert_eq!(fresh.state.failure.get().copied(), failure);
    }
}

#[test]
fn repeat_focus_never_resamples_after_unbound_second_press() {
    static IN_USE: AtomicBool = AtomicBool::new(false);
    let (finish, binding) = mpsc::channel();
    let (started, validated) = mpsc::channel();
    let (_send, validation) = mpsc::channel();
    let mut focus = RepeatFocus::start_with(deadline(), live(), &IN_USE, move |_| {
        binding.recv().unwrap();
        Ok(Gated {
            target: BoundEditor::bind(),
            started,
            validation,
            notification: None,
        })
    });
    focus.second_press(Instant::now());
    finish.send(()).unwrap();
    assert!(
        validated.recv().is_err(),
        "late binding must never validate"
    );
    assert_eq!(focus.confirm_second(), Err(Outcome::TargetUnavailable));
    assert_eq!(
        focus.state.failure.get(),
        Some(&(Stage::Second, Reason::Unbound))
    );
}

#[test]
fn repeat_focus_preserves_observer_setup_failure_at_second_press() {
    static PERMITS: [AtomicBool; 5] = [const { AtomicBool::new(false) }; 5];
    for (permit, reason) in PERMITS.iter().zip([
        Reason::Trust,
        Reason::ObserverCreation,
        Reason::RegisterWindow,
        Reason::RegisterField,
        Reason::Source,
    ]) {
        let mut focus =
            RepeatFocus::start_with::<Gated>(deadline(), live(), permit, move |_| Err(reason));
        focus.state.failure.wait();
        focus.second_press(Instant::now());
        assert_eq!(focus.confirm_second(), Err(Outcome::TargetUnavailable));
        assert_eq!(focus.state.failure.get(), Some(&(Stage::Bind, reason)));
    }
}

#[test]
fn repeat_focus_initial_failure_invalidates_queued_request() {
    static IN_USE: AtomicBool = AtomicBool::new(false);
    let (mut focus, finish) = RepeatFocus::pending_metadata(deadline(), live(), &IN_USE);
    focus.second_press(Instant::now());
    finish.send("readonly").unwrap();
    assert_eq!(focus.confirm_second(), Err(Outcome::TargetUnavailable));
    assert_eq!(
        focus.state.failure.get(),
        Some(&(Stage::Initial, Reason::Rejected(Gate::Writable)))
    );
}

#[test]
fn repeat_focus_switch_back_during_initial_validation_stays_invalid() {
    for reason in [
        Reason::Activated,
        Reason::WindowNotification,
        Reason::FieldNotification,
    ] {
        let (started, bound) = mpsc::channel();
        let (finish, validation) = mpsc::channel();
        let (mut focus, requests) = RepeatFocus::channel();
        let worker = focus.state.clone();
        let thread = std::thread::spawn(move || {
            observe(
                &worker,
                Gated {
                    target: BoundEditor::bind(),
                    started,
                    validation,
                    notification: (reason != Reason::Activated).then(|| (worker.clone(), reason)),
                },
                requests,
                deadline(),
                &live(),
            );
        });
        bound.recv().unwrap();
        focus.second_press(Instant::now());
        if reason == Reason::Activated {
            focus.state.changed(reason);
        }
        finish.send("").unwrap();
        assert_eq!(focus.confirm_second(), Err(Outcome::TargetUnavailable));
        thread.join().unwrap();
        assert_eq!(focus.state.failure.get(), Some(&(Stage::Observe, reason)));
    }
}

#[test]
fn repeat_focus_uses_request_budget_even_if_receipt_is_delayed() {
    for (offset, failure) in [
        (Some(0), None),
        (Some(1), Some(Reason::Timeout)),
        (None, Some(Reason::Disconnected)),
    ] {
        let (mut focus, requests) = RepeatFocus::channel();
        let _ = focus.state.bound.set(Instant::now());
        focus.second_press(Instant::now());
        let request = requests.recv().unwrap();
        let deadline = Instant::now() - Duration::from_secs(1);
        focus.second.as_mut().unwrap().deadline = deadline;
        if let Some(ms) = offset {
            request
                .reply
                .send(deadline + Duration::from_millis(ms))
                .unwrap();
        }
        drop(request);
        assert_eq!(focus.confirm_second().is_err(), failure.is_some());
        assert_eq!(
            focus.state.failure.get().copied(),
            failure.map(|reason| (Stage::Second, reason))
        );
    }
}
