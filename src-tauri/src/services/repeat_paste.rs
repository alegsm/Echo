//! One overlay reservation, one attempt. Renderer input never supplies text or a target.
use super::{transcript_delivery as delivery, transcription_jobs::TranscriptionJobs};
use crate::{
    audio::{CaptureReservation, DesktopAudioCapture},
    commands::stt::segments::CaptureDictations,
    storage::{EchoStorage, RepeatCandidate, RepeatRevision},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, Runtime};

// The hotkey reducer owns the 500 ms decision. These are resource/IPC deadlines only.
const ARM_TTL: Duration = Duration::from_millis(1250);
const LIFETIME: Duration = Duration::from_secs(3);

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

#[derive(Default)]
pub(crate) struct RepeatPaste {
    current: Mutex<Option<Arm>>,
}

struct Arm {
    intent: String,
    live: Arc<AtomicBool>,
    grant: Option<Grant>,
}

impl Drop for Arm {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

pub(crate) struct Grant {
    started: Instant,
    generation: u64,
    epoch: Epoch,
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

fn work<R: Runtime>(app: &AppHandle<R>) -> Option<(u64, u64)> {
    app.state::<CaptureDictations>()
        .idle_epoch(&app.state::<TranscriptionJobs>())
}

impl Epoch {
    // Sample before reservation, with no I/O or waits on busy registries.
    pub(crate) fn read<R: Runtime>(app: &AppHandle<R>) -> Option<Self> {
        Some(Self {
            revision: app.state::<EchoStorage>().repeat_revision()?,
            delivery: delivery::idle_epoch()?,
            work: work(app)?,
        })
    }
}

impl RepeatPaste {
    pub(crate) fn revoke(&self, intent: Option<&str>) {
        if let Ok(mut slot) = self.current.lock() {
            slot.take_if(|arm| intent.is_none_or(|id| arm.intent == id));
        }
    }

    pub(crate) fn arm<R: Runtime>(
        app: &AppHandle<R>,
        capture: &DesktopAudioCapture,
        reservation: &CaptureReservation,
        epoch: Option<Epoch>,
        observe: impl FnOnce(Instant, Arc<AtomicBool>) -> crate::platform::RepeatFocus,
    ) {
        let service = app.state::<Self>();
        let Ok(mut slot) = service.current.lock() else {
            return;
        };
        if !capture.is_current(reservation) {
            return;
        }
        slot.take();
        let Some(epoch) = epoch else { return };
        let started = Instant::now();
        let live = Arc::new(AtomicBool::new(true));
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
        *slot = Some(Arm {
            intent: reservation.intent_id.clone(),
            live: live.clone(),
            grant: Some(Grant {
                started,
                generation: reservation.generation,
                epoch,
                live: live.clone(),
                history,
                focus,
            }),
        });
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(ARM_TTL).await;
            handle.state::<Self>().expire(&live);
        });
    }

    /// Ends the arm that `live` belongs to, unless it was claimed.
    pub(crate) fn expire(&self, live: &Arc<AtomicBool>) {
        if let Ok(mut slot) = self.current.lock() {
            slot.take_if(|arm| Arc::ptr_eq(live, &arm.live) && arm.grant.is_some());
        }
    }

    pub(crate) fn claim(&self, intent: &str) -> Result<Grant, Outcome> {
        let mut grant = self
            .current
            .lock()
            .ok()
            .and_then(|mut slot| {
                slot.as_mut()
                    .filter(|arm| arm.intent == intent)?
                    .grant
                    .take()
            })
            .ok_or(Outcome::Busy)?;
        if grant.started.elapsed() > ARM_TTL {
            return Err(Outcome::Cancelled);
        }
        // Queue a second-edge observation without delaying the actor barrier.
        #[cfg(target_os = "macos")]
        grant.focus.second_press();
        #[cfg(not(target_os = "macos"))]
        grant.focus.second_press()?;
        Ok(grant)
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

impl Grant {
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
                && work(app) == Some(self.epoch.work)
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
    use std::cell::{Cell, RefCell};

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
                capture
                    .reserve(
                        owner("overlay"),
                        CaptureIntent {
                            purpose: CapturePurpose::PushToTalk,
                            intent_id: id.into(),
                        },
                    )
                    .unwrap()
            };
            let tap = reserve(case);
            let mut checks = 0;
            #[cfg(target_os = "macos")]
            let mut pending = None;
            #[cfg(target_os = "macos")]
            let mut switch = None;
            RepeatPaste::arm(app.handle(), &capture, &tap, epoch, |_deadline, _live| {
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
            });
            if case == "expired" {
                service
                    .current
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .grant
                    .as_mut()
                    .unwrap()
                    .started -= ARM_TTL;
            }
            assert!(service.claim("foreign").is_err());
            let grant = service.claim(case);
            assert!(service.claim(case).is_err());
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
            let newer = (case == "newer").then(|| reserve("foreign"));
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
