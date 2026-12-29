//! One overlay reservation, one attempt. Renderer input never supplies text or a target.
use super::transcript_delivery as delivery;
use super::transcription_jobs::TranscriptionJobs;
use crate::{
    audio::{CaptureReservation, DesktopAudioCapture},
    commands::stt::segments::CaptureDictations,
    storage::{EchoStorage, RepeatCandidate, RepeatRevision},
};
use std::cell::Cell;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, Runtime};

// The hotkey reducer owns the 500 ms decision. These are resource/IPC deadlines only.
const ARM_TTL: Duration = Duration::from_millis(1250);
const LIFETIME: Duration = Duration::from_secs(3);
/// How many gestures of one recording a newer one can replace. Echo then refuses the next one, because
/// it could not know all the older ones again.
const MAX_REPLACED: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Pasted,
    Copied,
    Empty,
    HistoryUnavailable,
    Busy,
    TargetUnavailable,
    Cancelled,
    ClipboardFailed,
    InsertionFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verification {
    Publication,
    Dispatch,
}

/// The answer to a fresh gesture before its second press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Gesture {
    /// A second press discards the recording and may repeat.
    Armed,
    /// A second press discards the recording and repeats nothing.
    Busy,
    /// The microphone is closed. The recording waits for a commit or a second press.
    Staged,
    /// The capture was still starting and is discarded. A second press may still repeat.
    Discarded,
    /// Nothing was done, because that recording or that gesture is over or the session is another.
    Cancelled,
}

#[derive(Default)]
pub(crate) struct RepeatPaste {
    /// The newest gesture, also once it is over. It alone tells which recording a late second press
    /// may still discard.
    current: Mutex<Option<Arm>>,
}

/// An intent, and its session once the overlay knows that.
type Recording<'a> = (&'a str, Option<&'a str>);

struct Arm {
    intent: String,
    /// Names a gesture in a recording that runs already. The press that starts one has none.
    gesture: Option<String>,
    generation: u64,
    waiting: Waiting,
    /// An older recording had the same intent, so a second press from before this start is about that.
    is_reused: bool,
    /// Every gesture of this recording that came before.
    replaced: Vec<String>,
    /// The overlay knew the session at the first press.
    is_named: bool,
    live: Arc<AtomicBool>,
    /// `None` once the second press took it. With a refusal that press only discards.
    grant: Option<Result<Grant, Outcome>>,
    discard: Discard,
}

impl Drop for Arm {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        self.waiting.end();
    }
}

/// Whether one gesture still waits for its second press. It takes no lock, so the thread of the
/// capture can ask right before a stage takes effect.
#[derive(Clone)]
pub(crate) struct Waiting {
    pressed: Instant,
    /// The second press came, or the gesture was revoked or replaced.
    is_over: Arc<AtomicBool>,
}

impl Waiting {
    fn since(pressed: Instant) -> Self {
        Self {
            pressed,
            is_over: Arc::default(),
        }
    }

    fn end(&self) {
        self.is_over.store(true, Ordering::Release);
    }

    /// Whether it still waits at `now`. Its timer may be late.
    pub(crate) fn is_open(&self, now: Instant) -> bool {
        !self.is_over.load(Ordering::Acquire) && in_time(self.pressed, now)
    }
}

/// Whether the capture of one gesture was discarded. Its stage and its second press can both ask for
/// that, and only the first of them does it. A stage that came too late does not count.
#[derive(Clone)]
pub(crate) struct Discard {
    /// The one capture that this is about.
    generation: u64,
    /// `None` if a stage was the first to ask and came too late. No other stage can act after that,
    /// and only one second press can.
    is_proven: Arc<OnceLock<Option<bool>>>,
}

impl Discard {
    /// Blocking. The second press runs `cancel` for that capture or waits for the stage that runs it.
    /// Answers whether the teardown is proven.
    pub(crate) fn confirm(&self, cancel: impl Fn(u64) -> bool) -> bool {
        let run = || cancel(self.generation);
        self.is_proven
            .get_or_init(|| Some(run()))
            .unwrap_or_else(run)
    }
}

/// The press that starts a recording.
pub(crate) struct FirstPress<'a> {
    /// When its call came in.
    pub(crate) edge: Instant,
    pub(crate) epoch: Option<Epoch>,
    pub(crate) observe: Box<Observe<'a>>,
}

type Observe<'a> = dyn FnOnce(Instant, Arc<AtomicBool>) -> crate::platform::RepeatFocus + Send + 'a;

impl FirstPress<'_> {
    /// Call it before the reservation.
    pub(crate) fn now<R: Runtime>(app: &AppHandle<R>) -> Self {
        Self {
            edge: Instant::now(),
            epoch: Epoch::read(app),
            observe: Box::new(crate::platform::RepeatFocus::start),
        }
    }
}

/// The stage of one gesture, which may have to wait for its turn. Ask `waiting` right before it does
/// anything.
pub(crate) struct Staging {
    pub(crate) waiting: Waiting,
    discard: Discard,
}

impl Staging {
    /// Blocking. Discards the capture in place of a commit. `cancel` has to ask the question that it
    /// gets right before it takes the capture away, and may do that only on a yes. The question takes
    /// no lock. After a no the second press can still discard the capture itself.
    pub(crate) fn discard(&self, cancel: impl FnOnce(u64, &dyn Fn() -> bool) -> bool) -> bool {
        let is_late = Cell::new(false);
        let may_act = || {
            is_late.set(!self.waiting.is_open(Instant::now()));
            !is_late.get()
        };
        let run = || {
            let is_proven = cancel(self.discard.generation, &may_act);
            (!is_late.get()).then_some(is_proven)
        };
        may_act() && *self.discard.is_proven.get_or_init(run) == Some(true)
    }
}

/// What a second press may do.
pub(crate) struct Claim {
    pub(crate) grant: Result<Grant, Outcome>,
    pub(crate) discard: Discard,
}

pub(crate) struct Grant {
    started: Instant,
    generation: u64,
    epoch: Epoch,
    /// The gesture came after the press that started the recording, whose own work then does not
    /// count.
    is_fresh: bool,
    live: Arc<AtomicBool>,
    history: mpsc::Receiver<Result<RepeatCandidate, Outcome>>,
    focus: crate::platform::RepeatFocus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Epoch {
    revision: RepeatRevision,
    work: (u64, u64),
    delivery: u64,
}

/// All work, or that beside the capture of the generation `own`.
fn work<R: Runtime>(app: &AppHandle<R>, own: Option<u64>) -> Option<(u64, u64)> {
    let dictations = app.state::<CaptureDictations>();
    let jobs = app.state::<TranscriptionJobs>();
    match own {
        Some(own) => {
            let capture = app.state::<DesktopAudioCapture>();
            dictations.idle_epoch_beside(&jobs, || capture.session_of(own))
        }
        None => dictations.idle_epoch(&jobs),
    }
}

impl Epoch {
    // Sample before reservation, with no I/O or waits on busy registries.
    pub(crate) fn read<R: Runtime>(app: &AppHandle<R>) -> Option<Self> {
        Self::sample(app, None)
    }

    fn sample<R: Runtime>(app: &AppHandle<R>, own: Option<u64>) -> Option<Self> {
        Some(Self {
            revision: app.state::<EchoStorage>().repeat_revision()?,
            delivery: delivery::idle_epoch()?,
            work: work(app, own)?,
        })
    }
}

impl RepeatPaste {
    pub(crate) fn revoke(&self, intent: Option<&str>) {
        self.end(|arm| intent.is_none_or(|id| arm.intent == id));
    }

    /// The press that started the recording dictates. A gesture that came after it stays.
    pub(crate) fn revoke_first(&self, intent: &str) {
        self.end(|arm| arm.intent == intent && arm.gesture.is_none());
    }

    /// Ends the newest gesture if it is the one that `is_meant`. Its second press can no longer
    /// repeat, but may still discard its own recording.
    fn end(&self, is_meant: impl FnOnce(&Arm) -> bool) {
        let mut slot = self.current.lock().ok();
        let arm = slot.as_mut().and_then(|slot| slot.as_mut());
        if let Some(arm) = arm.filter(|arm| is_meant(arm)) {
            arm.live.store(false, Ordering::Release);
            arm.waiting.end();
            if let Some(grant) = &mut arm.grant {
                *grant = Err(Outcome::Busy);
            }
        }
    }

    /// Reserves the capture of the `first` press and arms that press in one step. So its second press
    /// comes either before the reservation, which is refused then, or finds what it may discard.
    pub(crate) fn reserve<R: Runtime, E>(
        app: &AppHandle<R>,
        first: FirstPress<'_>,
        reserve: impl FnOnce() -> Result<CaptureReservation, E>,
    ) -> Result<CaptureReservation, E> {
        let service = app.state::<Self>();
        let slot = service.current.lock().ok();
        let reservation = reserve()?;
        if let Some(mut slot) = slot {
            // Ends the older gesture, so its observer lets go of the field.
            let older = slot.take().map(|arm| arm.intent.clone());
            let mut arm = Arm::new(
                app,
                ((&reservation.intent_id, None), None),
                reservation.generation,
                (first.edge, first.epoch),
                first.observe,
            );
            arm.is_reused = older.as_ref() == Some(&reservation.intent_id);
            *slot = Some(arm);
        }
        Ok(reservation)
    }

    /// Arms the first press of `gesture`, which went down at `edge`, in a recording of any length.
    /// What that recording did so far does not count as work, everything else does. Call it right at
    /// that press, because it judges by what holds now. The same press told again changes nothing.
    pub(crate) fn arm_fresh<R: Runtime>(
        app: &AppHandle<R>,
        (intent, session): Recording<'_>,
        gesture: &str,
        edge: Instant,
        observe: impl FnOnce(Instant, Arc<AtomicBool>) -> crate::platform::RepeatFocus,
    ) -> Gesture {
        let service = app.state::<Self>();
        let capture = app.state::<DesktopAudioCapture>();
        let Ok(mut slot) = service.current.lock() else {
            return Gesture::Cancelled;
        };
        let Some(generation) = capture.gesture_target(intent, session) else {
            return Gesture::Cancelled;
        };
        let mut replaced = Vec::new();
        if let Some(arm) = slot.as_mut().filter(|arm| arm.generation == generation) {
            if arm.gesture.as_deref() == Some(gesture) {
                return arm.answer();
            }
            // Without a grant a second press discards this recording already.
            if arm.grant.is_none()
                || edge < arm.waiting.pressed
                || arm.replaced.iter().any(|id| id == gesture)
                || arm.replaced.len() >= MAX_REPLACED
            {
                return Gesture::Cancelled;
            }
            replaced = std::mem::take(&mut arm.replaced);
            replaced.extend(arm.gesture.take());
        }
        slot.take();
        let sampled = Epoch::sample(app, Some(generation));
        let names = ((intent, session), Some(gesture));
        let mut arm = Arm::new(app, names, generation, (edge, sampled), observe);
        arm.replaced = replaced;
        let answer = arm.answer();
        *slot = Some(arm);
        answer
    }

    /// Ends the arm that `live` belongs to, unless it was claimed.
    pub(crate) fn expire(&self, live: &Arc<AtomicBool>) {
        self.end(|arm| Arc::ptr_eq(live, &arm.live) && arm.grant.is_some());
    }

    /// The stage of `gesture`, whose call came in at `edge`. Call it before that waits for a thread.
    pub(crate) fn staging(
        &self,
        capture: &DesktopAudioCapture,
        (intent, session): Recording<'_>,
        gesture: &str,
        edge: Instant,
    ) -> Option<Staging> {
        let slot = self.current.lock().ok()?;
        slot.as_ref()
            .filter(|arm| arm.is_of(intent, Some(gesture)))
            .filter(|arm| edge >= arm.waiting.pressed && arm.waiting.is_open(edge))
            .filter(|arm| arm.has_session(capture, session))
            // Without a session the stage discards. This recording had one that can be committed.
            .filter(|arm| session.is_some() || !arm.is_named)
            .map(|arm| Staging {
                waiting: arm.waiting.clone(),
                discard: arm.discard.clone(),
            })
    }

    /// The second press of `gesture`, or without one of the press that started the recording. It went
    /// down at `edge`. Call it before that waits for a thread, because it settles which recording the
    /// press is about. `None` when that is not the newest gesture, was claimed before or belongs to
    /// another session. Nothing may be discarded or is used up then. A gesture that is over discards
    /// its own recording and repeats nothing.
    pub(crate) fn claim(
        &self,
        capture: &DesktopAudioCapture,
        (intent, session): Recording<'_>,
        gesture: Option<&str>,
        edge: Instant,
    ) -> Option<Claim> {
        let mut slot = self.current.lock().ok()?;
        let Some(arm) = slot.as_mut().filter(|arm| arm.intent == intent) else {
            if gesture.is_none() {
                capture.refuse_start(intent);
            }
            return None;
        };
        // The calls of one start can overtake each other, so a press from before that still is its
        // own, unless an older recording had the same names.
        let is_older = edge < arm.waiting.pressed && (gesture.is_some() || arm.is_reused);
        if is_older || !arm.is_of(intent, gesture) || !arm.has_session(capture, session) {
            return None;
        }
        let (grant, discard) = (arm.grant.take()?, arm.discard.clone());
        arm.waiting.end();
        drop(slot);
        Some(Claim {
            grant: grant.and_then(|grant| grant.second_press(edge)),
            discard,
        })
    }

    pub(crate) fn after_cancel<R: Runtime>(
        grant: Result<Grant, Outcome>,
        confirmed: bool,
        app: &AppHandle<R>,
        platform: &impl RepeatPlatform,
        sleep: impl Fn(Duration),
        #[cfg(target_os = "macos")] warn: impl FnOnce(std::fmt::Arguments<'_>),
    ) -> Result<Outcome, Outcome> {
        if !confirmed {
            return Err(Outcome::Cancelled);
        }
        let mut grant = grant?;
        let result = grant.deliver(app, platform, sleep);
        #[cfg(target_os = "macos")]
        grant.focus.report(result, warn);
        result
    }
}

impl Arm {
    /// Without a sampled epoch the gesture can only discard.
    fn new<R: Runtime>(
        app: &AppHandle<R>,
        ((intent, session), gesture): (Recording<'_>, Option<&str>),
        generation: u64,
        (started, sampled): (Instant, Option<Epoch>),
        observe: impl FnOnce(Instant, Arc<AtomicBool>) -> crate::platform::RepeatFocus,
    ) -> Self {
        let live = Arc::new(AtomicBool::new(true));
        let grant = sampled.map(|epoch| {
            let focus = observe(started + LIFETIME, live.clone());
            let (send, history) = mpsc::sync_channel(1);
            let handle = app.clone();
            let active = live.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if active.load(Ordering::Acquire) && started.elapsed() < ARM_TTL {
                    let result = handle
                        .state::<EchoStorage>()
                        .repeat_candidate(epoch.revision, started + ARM_TTL)
                        .map_err(|_| Outcome::HistoryUnavailable)
                        .and_then(|value| value.ok_or(Outcome::Empty));
                    let _ = send.send(result);
                }
            });
            Grant {
                started,
                generation,
                epoch,
                is_fresh: gesture.is_some(),
                live: live.clone(),
                history,
                focus,
            }
        });
        let handle = app.clone();
        let expiring = live.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(ARM_TTL.saturating_sub(started.elapsed())).await;
            handle.state::<RepeatPaste>().expire(&expiring);
        });
        Self {
            intent: intent.to_owned(),
            gesture: gesture.map(str::to_owned),
            generation,
            waiting: Waiting::since(started),
            is_reused: false,
            replaced: Vec::new(),
            is_named: session.is_some(),
            live,
            grant: Some(grant.ok_or(Outcome::Busy)),
            discard: Discard {
                generation,
                is_proven: Arc::default(),
            },
        }
    }

    /// What its first press hears, however often that asks.
    fn answer(&self) -> Gesture {
        if !self.waiting.is_open(Instant::now()) {
            return Gesture::Cancelled;
        }
        match &self.grant {
            Some(Ok(_)) => Gesture::Armed,
            _ => Gesture::Busy,
        }
    }

    fn is_of(&self, intent: &str, gesture: Option<&str>) -> bool {
        self.intent == intent && self.gesture.as_deref() == gesture
    }

    /// Whether `session` is the one that the capture of this gesture got. The overlay names none
    /// before it knows that, and the gesture alone tells the capture then.
    fn has_session(&self, capture: &DesktopAudioCapture, session: Option<&str>) -> bool {
        session.is_none_or(|id| capture.session_of(self.generation).as_deref() == Some(id))
    }
}

/// Whether a gesture whose first press was at `pressed` can go on at `now`.
fn in_time(pressed: Instant, now: Instant) -> bool {
    now.saturating_duration_since(pressed) <= ARM_TTL
}

impl Grant {
    /// Checks what held when the press went down, however long its call has waited since.
    fn second_press(mut self, edge: Instant) -> Result<Self, Outcome> {
        if !in_time(self.started, edge) {
            return Err(Outcome::Cancelled);
        }
        // Queue a second-edge observation without delaying the actor barrier.
        #[cfg(target_os = "macos")]
        self.focus.second_press(edge);
        #[cfg(not(target_os = "macos"))]
        self.focus.second_press(edge)?;
        Ok(self)
    }

    fn deliver<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        platform: &impl RepeatPlatform,
        sleep: impl Fn(Duration),
    ) -> Result<Outcome, Outcome> {
        // Keep early refusal ahead of the History wait, but only report it
        // once the command has confirmed cancellation.
        #[cfg(target_os = "macos")]
        if !self.focus.queued() {
            return Err(Outcome::TargetUnavailable);
        }
        let storage = app.state::<EchoStorage>();
        let capture = app.state::<DesktopAudioCapture>();
        let deadline = self.started + LIFETIME;
        let own = self.is_fresh.then_some(self.generation);
        let candidate = self
            .history
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| Outcome::HistoryUnavailable)??;
        self.focus.confirm_second()?;
        let permit = delivery::reserve(Some(self.epoch.delivery)).map_err(|_| Outcome::Busy)?;
        let live = || {
            self.focus.unchanged()
                && self.live.load(Ordering::Acquire)
                && Instant::now() < deadline
                && capture.last_generation() == self.generation
                && permit.uncontested()
                && work(app, own) == Some(self.epoch.work)
                && storage.repeat_current(self.epoch.revision)
        };
        let verify = |check| {
            if !self.focus.unchanged() {
                return Err(Outcome::TargetUnavailable);
            }
            if storage.repeat_revision() != Some(self.epoch.revision) {
                return Err(Outcome::HistoryUnavailable);
            }
            if !live() {
                return Err(Outcome::Busy);
            }
            let current = storage
                .repeat_candidate(self.epoch.revision, deadline)
                .map_err(|_| Outcome::HistoryUnavailable)?;
            if current.as_ref() != Some(&candidate) {
                return Err(Outcome::HistoryUnavailable);
            }
            self.focus.verify(check)?;
            if !live() {
                return Err(Outcome::Busy);
            }
            Ok(())
        };
        delivery::serialized(|| {
            repeat(
                platform,
                &candidate.text,
                self.focus.paste(),
                candidate.restore,
                verify,
                live,
                sleep,
            )
        })
        .map_err(|_| Outcome::Busy)?
    }
}

pub(crate) trait RepeatPlatform: delivery::DeliveryPlatform {
    fn publish(&self, text: &str, live: impl Fn() -> bool) -> Result<(u64, Option<String>), ()>;
    fn owned(&self, text: &str, generation: u64) -> bool;
    fn same_generation(&self, generation: u64) -> bool;
}

fn repeat(
    platform: &impl RepeatPlatform,
    text: &str,
    paste: bool,
    restore: bool,
    verify: impl Fn(Verification) -> Result<(), Outcome>,
    live: impl Fn() -> bool,
    sleep: impl Fn(Duration),
) -> Result<Outcome, Outcome> {
    verify(Verification::Publication)?;
    let (generation, previous) = platform
        .publish(text, &live)
        .map_err(|_| Outcome::ClipboardFailed)?;
    if !paste {
        return Ok(Outcome::Copied);
    }
    sleep(Duration::from_millis(250));
    // Reading a clipboard can block on a different application. Check the field
    // after the read, then sample the counter again just before dispatch.
    let result = platform
        .owned(text, generation)
        .then_some(())
        .ok_or(Outcome::ClipboardFailed)
        .and_then(|()| verify(Verification::Dispatch))
        .and_then(|()| {
            if !platform.same_generation(generation) {
                return Err(Outcome::ClipboardFailed);
            }
            if !live() {
                return Err(Outcome::Busy);
            }
            platform.paste().map_err(|_| Outcome::InsertionFailed)?;
            Ok(Outcome::Pasted)
        });
    if let Some(previous) = previous.filter(|_| restore) {
        sleep(Duration::from_millis(150));
        let _ = platform.restore_if_owned(&previous, text, generation);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{
        tests::fixtures::{owner, spawn_coordinator, FakeBackend},
        CancelCapture, CaptureIntent, CapturePurpose,
    };
    use crate::platform::RepeatFocus;
    use crate::storage::{
        test_support::{initialized, transcript},
        SettingsPatch,
    };
    use delivery::DeliveryPlatform;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Scratch {
        text: RefCell<String>,
        generation: Cell<u64>,
        injections: Cell<usize>,
        marker_failure: bool,
        partial: bool,
    }
    impl delivery::DeliveryPlatform for Scratch {
        fn snapshot(&self) -> Result<String, ()> {
            Ok(self.text.borrow().clone())
        }
        fn publish_protected(&self, text: &str) -> Result<u64, ()> {
            if self.marker_failure {
                return Err(());
            }
            self.generation.set(self.generation.get() + 1);
            self.text.replace(text.into());
            Ok(self.generation.get())
        }
        fn paste(&self) -> Result<(), ()> {
            self.injections.set(self.injections.get() + 1);
            if self.partial {
                Err(())
            } else {
                Ok(())
            }
        }
        fn restore_if_owned(&self, previous: &str, text: &str, generation: u64) -> Result<(), ()> {
            if self.owned(text, generation) {
                self.text.replace(previous.into());
            }
            Ok(())
        }
    }
    impl RepeatPlatform for Scratch {
        fn publish(
            &self,
            text: &str,
            live: impl Fn() -> bool,
        ) -> Result<(u64, Option<String>), ()> {
            if !live() {
                return Err(());
            }
            let prior = self.snapshot().ok();
            Ok((self.publish_protected(text)?, prior))
        }
        fn owned(&self, text: &str, generation: u64) -> bool {
            crate::platform::clipboard_is_owned(
                generation,
                self.generation.get(),
                text,
                &self.text.borrow(),
            )
        }
        fn same_generation(&self, generation: u64) -> bool {
            self.generation.get() == generation
        }
    }

    #[test]
    fn repeat_uses_a_single_protected_write_and_never_replays_partial_input() {
        for case in [
            "paste",
            "copy",
            "marker",
            "copy_marker",
            "partial",
            "identical",
            "different",
            "during_focus",
            "late_copy",
            "no_restore",
            "target",
            "lost",
            "lost_newer",
            "revoked",
        ] {
            let clipboard = Scratch {
                text: RefCell::new("before".into()),
                marker_failure: case.ends_with("marker"),
                partial: case == "partial",
                ..Default::default()
            };
            let waits = RefCell::new(Vec::new());
            let paste = !case.starts_with("copy");
            let current = Cell::new(true);
            let outcome = repeat(
                &clipboard,
                "speech",
                paste,
                case != "no_restore",
                |check| {
                    if case == "target"
                        || (case.starts_with("lost") && check == Verification::Dispatch)
                    {
                        return Err(Outcome::TargetUnavailable);
                    }
                    if case == "during_focus" && clipboard.generation.get() == 1 {
                        clipboard.generation.set(2);
                    }
                    Ok(())
                },
                || current.get(),
                |duration| {
                    waits.borrow_mut().push(duration.as_millis());
                    if duration.as_millis() == 250 {
                        match case {
                            "identical" => clipboard.generation.set(2),
                            "different" => {
                                clipboard.text.replace("other".into());
                                clipboard.generation.set(2);
                            }
                            "revoked" => current.set(false),
                            _ => {}
                        }
                    } else if matches!(case, "late_copy" | "lost_newer") {
                        clipboard.text.replace("later".into());
                        clipboard.generation.set(2);
                    }
                },
            );
            let (expected, attempts, text) = match case {
                "paste" => (Ok(Outcome::Pasted), 1, "before"),
                "no_restore" => (Ok(Outcome::Pasted), 1, "speech"),
                "late_copy" => (Ok(Outcome::Pasted), 1, "later"),
                "copy" => (Ok(Outcome::Copied), 0, "speech"),
                "marker" | "copy_marker" => (Err(Outcome::ClipboardFailed), 0, "before"),
                "partial" => (Err(Outcome::InsertionFailed), 1, "before"),
                "identical" | "during_focus" => (Err(Outcome::ClipboardFailed), 0, "speech"),
                "different" => (Err(Outcome::ClipboardFailed), 0, "other"),
                "revoked" => (Err(Outcome::Busy), 0, "before"),
                "target" | "lost" => (Err(Outcome::TargetUnavailable), 0, "before"),
                "lost_newer" => (Err(Outcome::TargetUnavailable), 0, "later"),
                _ => unreachable!(),
            };
            assert_eq!(outcome, expected, "{case}");
            assert_eq!(clipboard.injections.get(), attempts, "{case}");
            assert_eq!(clipboard.text.borrow().as_str(), text, "{case}");
            let expected: &[u128] = if !paste || clipboard.generation.get() == 0 {
                &[]
            } else if case == "no_restore" {
                &[250]
            } else {
                &[250, 150]
            };
            assert_eq!(&*waits.borrow(), expected, "{case}");
        }
    }

    #[test]
    fn repeat_one_shot_reservation_survives_only_unchanged_history_focus_and_idle_work() {
        let _admissions = delivery::ADMISSION_FIXTURE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = initialized(&dir.path().join("repeat.db"));
        storage
            .update_settings(
                0,
                SettingsPatch {
                    paste_after_transcription: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        let (backend, _input) = FakeBackend::continuous();
        let capture = spawn_coordinator(backend, Default::default());
        let app = tauri::test::mock_builder()
            .manage(storage)
            .manage(capture.clone())
            .manage(RepeatPaste::default())
            .manage(CaptureDictations::default())
            .manage(TranscriptionJobs::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let service = app.state::<RepeatPaste>();
        let storage = app.state::<EchoStorage>();
        let text = " \tSaved change 🎧\n";
        let now = storage.current_timestamp().unwrap();
        storage.append_transcript(transcript("a", &now)).unwrap();
        for case in [
            "paste",
            "copy",
            "unready",
            #[cfg(target_os = "macos")]
            "pending",
            #[cfg(target_os = "macos")]
            "notification",
            #[cfg(target_os = "macos")]
            "cancelled",
            "second",
            "publication",
            "switch",
            "deleted",
            "during_wait",
            "overlap",
            "revoked",
            "newer",
            "expired",
            "changed_setting",
        ] {
            let mut row = transcript("b", &now);
            row.text = text.into();
            storage.append_transcript(row).unwrap();
            let epoch = Epoch::read(app.handle());
            let reserve = |id: &str| {
                capture.reserve(
                    owner("overlay"),
                    CaptureIntent {
                        purpose: CapturePurpose::PushToTalk,
                        intent_id: id.into(),
                    },
                )
            };
            let mut checks = 0;
            #[cfg(target_os = "macos")]
            let mut pending = None;
            #[cfg(target_os = "macos")]
            let mut switch = None;
            let observe = |_deadline, _live| {
                #[cfg(target_os = "macos")]
                if case == "pending" {
                    static IN_USE: AtomicBool = AtomicBool::new(false);
                    let (focus, finish) = RepeatFocus::pending_metadata(_deadline, _live, &IN_USE);
                    pending = Some(finish);
                    return focus;
                }
                let focus = RepeatFocus::simulated(
                    case != "copy",
                    !matches!(case, "unready" | "cancelled"),
                    move || {
                        assert_ne!(case, "copy");
                        checks += 1;
                        !matches!(
                            (case, checks),
                            ("second", 1) | ("publication", 2) | ("switch", 3)
                        )
                    },
                );
                #[cfg(target_os = "macos")]
                if case == "notification" {
                    switch = Some(focus.simulate_switch());
                }
                focus
            };
            let first = FirstPress {
                edge: Instant::now(),
                epoch,
                observe: Box::new(observe),
            };
            RepeatPaste::reserve(app.handle(), first, || reserve(case)).unwrap();
            if case == "expired" {
                service
                    .current
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .grant
                    .as_mut()
                    .and_then(|grant| grant.as_mut().ok())
                    .unwrap()
                    .started -= ARM_TTL;
            }
            let claim = |intent| service.claim(&capture, (intent, None), None, Instant::now());
            assert!(claim("unknown").is_none());
            let grant = claim(case).unwrap().grant;
            assert!(claim(case).is_none());
            if case == "overlap" {
                drop(delivery::admit().unwrap());
            }
            capture
                .cancel_recopy(
                    CancelCapture {
                        owner: owner("overlay"),
                        intent_id: case.into(),
                        session_id: None,
                        reason: "recopy_gesture",
                    },
                    || {},
                )
                .unwrap();
            #[cfg(target_os = "macos")]
            if let Some(finish) = pending {
                finish.send("").unwrap();
            }
            if case == "deleted" {
                storage.delete_transcript("b", 1).unwrap();
            }
            if case == "revoked" {
                service.revoke(None);
            }
            if case == "changed_setting" {
                storage
                    .update_settings(
                        1,
                        SettingsPatch {
                            recopy_on_double_tap: Some(false),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            let newer = (case == "newer").then(|| reserve("foreign").unwrap());
            let board = Scratch::default();
            #[cfg(target_os = "macos")]
            let mut warnings = Vec::new();
            let result = RepeatPaste::after_cancel(
                grant,
                case != "cancelled",
                app.handle(),
                &board,
                |wait| {
                    #[cfg(target_os = "macos")]
                    if wait.as_millis() == 250 {
                        if let Some(switch) = &switch {
                            switch();
                        }
                    }
                    assert_ne!(case, "copy");
                    if case == "during_wait" && wait.as_millis() == 250 {
                        storage.delete_transcript("b", 1).unwrap();
                    }
                },
                #[cfg(target_os = "macos")]
                |message| warnings.push(message.to_string()),
            );
            #[cfg(target_os = "macos")]
            {
                if case == "cancelled" {
                    assert_eq!(result, Err(Outcome::Cancelled));
                }
                let expected = match case {
                    "unready" => Some("Second reason=Unbound"),
                    "second" => Some("Second reason=FieldChanged"),
                    "publication" => Some("Verify(Publication) reason=FieldChanged"),
                    "switch" => Some("Verify(Dispatch) reason=FieldChanged"),
                    "notification" => Some("Observe reason=FieldNotification"),
                    _ => None,
                };
                assert_eq!(
                    warnings,
                    expected
                        .map(|suffix| format!("repeat_focus stage={suffix}"))
                        .as_slice(),
                    "{case}"
                );
                assert_eq!(
                    result == Err(Outcome::TargetUnavailable),
                    expected.is_some()
                );
                if case == "notification" {
                    assert_eq!(board.generation.get(), 1);
                    assert_eq!(board.text.borrow().as_str(), "");
                }
            }
            let success = matches!(case, "paste" | "pending" | "copy");
            if case == "copy" {
                assert_eq!(result, Ok(Outcome::Copied));
                assert_eq!(board.text.borrow().as_str(), text);
            }
            assert_eq!(result.is_ok(), success, "{case} {result:?}");
            assert_eq!(
                board.injections.get(),
                usize::from(matches!(case, "paste" | "pending")),
                "{case}"
            );
            if !success && !matches!(case, "switch" | "notification" | "during_wait") {
                assert_eq!(board.generation.get(), 0, "{case}");
            }
            if let Some(next) = newer {
                assert!(capture.is_current(&next));
                capture.cancel_start(&next, "test");
            }
            if !matches!(case, "deleted" | "during_wait") {
                assert_eq!(
                    storage.get_transcript("b").unwrap().unwrap().record.text,
                    text
                );
                storage.delete_transcript("b", 1).unwrap();
            }
            assert_eq!(storage.list_history(1, None).unwrap().total_count, 1);
        }
    }
}
