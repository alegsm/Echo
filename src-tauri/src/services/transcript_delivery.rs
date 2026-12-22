//! Native clipboard delivery. Clipboard contents never leave this service's platform boundary.
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::services::runtime::Activity;

static DELIVERY_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(super) static ADMISSION_FIXTURE: Mutex<()> = Mutex::new(());

// Six completed native jobs plus two explicit copies can wait for clipboard ownership.
const MAX_PENDING_DELIVERIES: usize = 8;
struct Admissions {
    count: usize,
    epoch: u64,
    settled: Option<Instant>,
}
static ADMISSIONS: Mutex<Admissions> = Mutex::new(Admissions {
    count: 0,
    epoch: 0,
    settled: None,
});

/// Reserve before spawning a worker so renderer invocations cannot grow an unbounded native queue.
pub struct DeliveryPermit(u64);

pub fn admit() -> Result<DeliveryPermit, DeliveryError> {
    reserve(None)
}

pub(crate) fn idle_epoch() -> Option<u64> {
    let state = ADMISSIONS.try_lock().ok()?;
    (state.count == 0).then_some(state.epoch)
}

pub(crate) fn reserve(expected: Option<u64>) -> Result<DeliveryPermit, DeliveryError> {
    let mut state = ADMISSIONS
        .lock()
        .map_err(|_| DeliveryError::ClipboardFailed)?;
    if state.count >= MAX_PENDING_DELIVERIES
        || expected.is_some_and(|epoch| state.count != 0 || state.epoch != epoch)
    {
        return Err(DeliveryError::ClipboardFailed);
    }
    state.count += 1;
    state.epoch = state.epoch.wrapping_add(1);
    Ok(DeliveryPermit(state.epoch))
}

impl DeliveryPermit {
    pub(crate) fn uncontested(&self) -> bool {
        ADMISSIONS
            .try_lock()
            .is_ok_and(|state| state.count == 1 && state.epoch == self.0)
    }
}

impl Drop for DeliveryPermit {
    fn drop(&mut self) {
        let mut state = ADMISSIONS.lock().unwrap_or_else(|p| p.into_inner());
        state.settled = Some(Instant::now());
        state.count -= 1;
    }
}

/// Running while any delivery or explicit Copy holds a permit.
#[cfg_attr(not(echo_update_install), allow(dead_code))]
pub fn activity() -> Activity {
    let state = ADMISSIONS.lock().unwrap_or_else(|p| p.into_inner());
    if state.count > 0 {
        Activity::Running
    } else {
        Activity::Quiet(state.settled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum DeliveryError {
    ClipboardFailed,
    InsertionFailed,
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Pasted,
    Copied,
}

pub trait DeliveryPlatform {
    fn snapshot(&self) -> Result<String, ()>;
    fn publish_protected(&self, text: &str) -> Result<u64, ()>;
    fn paste(&self) -> Result<(), ()>;
    fn restore_if_owned(&self, previous: &str, text: &str, generation: u64) -> Result<(), ()>;
}

pub fn serialized<T>(operation: impl FnOnce() -> T) -> Result<T, DeliveryError> {
    let _guard = DELIVERY_LOCK
        .lock()
        .map_err(|_| DeliveryError::ClipboardFailed)?;
    Ok(operation())
}

#[cfg(test)]
fn deliver(
    platform: &impl DeliveryPlatform,
    sleep: impl Fn(Duration),
    text: &str,
    paste_after_transcription: bool,
    restore_clipboard: bool,
) -> Result<DeliveryOutcome, DeliveryError> {
    deliver_authorized(
        || true,
        platform,
        sleep,
        text,
        paste_after_transcription,
        restore_clipboard,
    )
}

pub fn deliver_authorized(
    live: impl Fn() -> bool,
    platform: &impl DeliveryPlatform,
    sleep: impl Fn(Duration),
    text: &str,
    paste_after_transcription: bool,
    restore_clipboard: bool,
) -> Result<DeliveryOutcome, DeliveryError> {
    let previous = if paste_after_transcription && restore_clipboard {
        platform.snapshot().ok()
    } else {
        None
    };
    if !live() {
        return Err(DeliveryError::ClipboardFailed);
    }
    let generation = platform
        .publish_protected(text)
        .map_err(|_| DeliveryError::ClipboardFailed)?;
    if !paste_after_transcription {
        #[cfg(target_os = "macos")]
        crate::services::performance::mark_copy();
        return Ok(DeliveryOutcome::Copied);
    }
    sleep(Duration::from_millis(250));
    let outcome = if live() { platform.paste() } else { Err(()) }
        .map(|()| {
            #[cfg(target_os = "macos")]
            crate::services::performance::mark_paste();
            DeliveryOutcome::Pasted
        })
        .map_err(|_| DeliveryError::InsertionFailed);
    if let Some(previous) = previous {
        sleep(Duration::from_millis(150));
        // Restoration is best effort; it cannot replace the authoritative insertion outcome.
        let _ = platform.restore_if_owned(&previous, text, generation);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Clipboard {
        text: String,
        generation: u64,
        calls: Vec<&'static str>,
        fail: &'static str,
        close_bumps_generation: bool,
    }
    struct Platform(RefCell<Clipboard>);
    impl Platform {
        fn new(fail: &'static str) -> Self {
            Self(RefCell::new(Clipboard {
                text: "previous".into(),
                generation: 1,
                calls: vec![],
                fail,
                close_bumps_generation: false,
            }))
        }
    }
    struct Publication<'a>(&'a RefCell<Clipboard>);
    impl Drop for Publication<'_> {
        fn drop(&mut self) {
            let mut clipboard = self.0.borrow_mut();
            if clipboard.close_bumps_generation {
                clipboard.generation += 1;
            }
        }
    }
    impl DeliveryPlatform for Platform {
        fn snapshot(&self) -> Result<String, ()> {
            let mut clipboard = self.0.borrow_mut();
            clipboard.calls.push("snapshot");
            if clipboard.fail == "snapshot" {
                Err(())
            } else {
                Ok(clipboard.text.clone())
            }
        }
        fn publish_protected(&self, text: &str) -> Result<u64, ()> {
            self.0.borrow_mut().calls.push("protected");
            let previous = self.0.borrow().text.clone();
            crate::platform::publish_clipboard(
                Publication(&self.0),
                Some(&previous),
                |_| {
                    let mut clipboard = self.0.borrow_mut();
                    clipboard.text.clear();
                    clipboard.generation += 1;
                    if matches!(clipboard.fail, "write" | "marker") {
                        return Err(());
                    }
                    clipboard.text = text.into();
                    Ok(())
                },
                |_, previous| {
                    self.0.borrow_mut().text = previous.into();
                    Ok(())
                },
                || self.0.borrow().generation,
            )
        }
        fn paste(&self) -> Result<(), ()> {
            let mut clipboard = self.0.borrow_mut();
            clipboard.calls.push("paste");
            if clipboard.fail == "paste" {
                Err(())
            } else {
                Ok(())
            }
        }
        fn restore_if_owned(&self, previous: &str, text: &str, generation: u64) -> Result<(), ()> {
            let mut clipboard = self.0.borrow_mut();
            clipboard.calls.push("restore");
            if clipboard.fail == "restore" {
                return Err(());
            }
            if crate::platform::clipboard_is_owned(
                generation,
                clipboard.generation,
                text,
                &clipboard.text,
            ) {
                clipboard.text = previous.into();
                clipboard.generation += 1;
            }
            Ok(())
        }
    }

    #[test]
    fn paste_publishes_the_exact_multiline_transcript_once() {
        let text = " \t🎧 Mañana\nSur_42\u{2028}¡Ana!\u{2029} \r\n";
        let platform = Platform::new("");
        assert_eq!(
            deliver(&platform, |_| {}, text, true, false),
            Ok(DeliveryOutcome::Pasted)
        );
        let clipboard = platform.0.borrow();
        assert_eq!(clipboard.calls, ["protected", "paste"]);
        assert_eq!(clipboard.text, text);
    }

    #[test]
    fn revoked_delivery_skips_publication_or_paste_and_restores_if_owned() {
        for before_publication in [true, false] {
            let platform = Platform::new("");
            let live = std::cell::Cell::new(!before_publication);
            assert!(deliver_authorized(
                || live.get(),
                &platform,
                |_| live.set(false),
                "speech",
                true,
                true
            )
            .is_err());
            let clipboard = platform.0.borrow();
            assert!(!clipboard.calls.contains(&"paste"));
            assert_eq!(clipboard.calls.contains(&"protected"), !before_publication);
            assert_eq!(clipboard.text, "previous");
        }
    }

    // Keep: Windows synthesizes text formats at close, changing the ownership sequence.
    #[test]
    fn transcript_delivery_restores_using_generation_after_publication_closes() {
        let platform = Platform::new("");
        platform.0.borrow_mut().close_bumps_generation = true;
        assert_eq!(
            deliver(&platform, |_| {}, "transcript", true, true),
            Ok(DeliveryOutcome::Pasted)
        );
        assert_eq!(platform.0.borrow().text, "previous");
    }

    // Keep: publication rollback protects saved text even when cleanup restoration is disabled.
    #[test]
    fn transcript_delivery_publication_failure_rolls_back_before_returning() {
        for paste in [false, true] {
            for restore in [false, true] {
                for failure in ["marker", "write"] {
                    let platform = Platform::new(failure);
                    assert_eq!(
                        deliver(
                            &platform,
                            |_| panic!("failed publication must not wait"),
                            "transcript",
                            paste,
                            restore
                        ),
                        Err(DeliveryError::ClipboardFailed)
                    );
                    let clipboard = platform.0.borrow();
                    assert_eq!(clipboard.text, "previous");
                    assert!(!clipboard.calls.contains(&"paste"));
                }
            }
        }
    }

    // Keep: overload is rejected before spawning, and every exit returns its admission slot.
    // The update gate's activity read shares these process-wide counters, so it is proved
    // here rather than in a parallel test: running while any permit is held, then quiet
    // since the last one dropped.
    #[test]
    fn transcript_delivery_bounds_pending_native_work() {
        let _admissions = ADMISSION_FIXTURE.lock().unwrap();
        let epoch = idle_epoch().unwrap();
        let permit = reserve(Some(epoch)).unwrap();
        assert!(permit.uncontested());
        assert!(idle_epoch().is_none());
        drop(admit().unwrap());
        assert!(!permit.uncontested());
        drop(permit);
        assert!(reserve(Some(epoch)).is_err());
        let mut permits: Vec<_> = (0..MAX_PENDING_DELIVERIES)
            .map(|_| admit().unwrap())
            .collect();
        assert!(matches!(admit(), Err(DeliveryError::ClipboardFailed)));
        assert_eq!(activity(), Activity::Running);
        permits.pop();
        let replacement = admit().unwrap();
        drop(permits);
        assert_eq!(activity(), Activity::Running);
        let before_last_drop = Instant::now();
        drop(replacement);
        assert!(
            matches!(activity(), Activity::Quiet(Some(settled)) if settled >= before_last_drop),
            "{:?}",
            activity()
        );
        assert!(admit().is_ok());
    }

    // Keep: one native operation owns snapshot, protected publication, both waits and cleanup.
    #[test]
    fn transcript_delivery_policy_and_failure_matrix() {
        #[cfg(target_os = "macos")]
        {
            const CHILD: &str = "ECHO_TEST_PERF_DELIVERY_CHILD";
            if std::env::var_os(CHILD).is_none() {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child.env(CHILD, "1").args([
                    "--exact",
                    "services::transcript_delivery::tests::transcript_delivery_policy_and_failure_matrix",
                    "--nocapture",
                ]);
                assert!(
                    child.status().unwrap().success(),
                    "perf delivery child failed"
                );
                return;
            }
        }
        #[cfg(target_os = "macos")]
        let perf_events = {
            let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
            let sink = std::sync::Arc::clone(&events);
            crate::services::performance::enable_global_for_test(
                1,
                Duration::from_millis(15),
                move |line| sink.lock().unwrap().push(line.to_owned()),
            );
            events
        };
        for (paste, restore, failure, expected, calls, waits, text) in [
            (
                true,
                true,
                "",
                Ok(DeliveryOutcome::Pasted),
                vec!["snapshot", "protected", "paste", "restore"],
                vec![250, 150],
                "previous",
            ),
            (
                true,
                false,
                "",
                Ok(DeliveryOutcome::Pasted),
                vec!["protected", "paste"],
                vec![250],
                "transcript",
            ),
            (
                false,
                true,
                "",
                Ok(DeliveryOutcome::Copied),
                vec!["protected"],
                vec![],
                "transcript",
            ),
            (
                false,
                false,
                "",
                Ok(DeliveryOutcome::Copied),
                vec!["protected"],
                vec![],
                "transcript",
            ),
            (
                true,
                true,
                "snapshot",
                Ok(DeliveryOutcome::Pasted),
                vec!["snapshot", "protected", "paste"],
                vec![250],
                "transcript",
            ),
            (
                true,
                true,
                "write",
                Err(DeliveryError::ClipboardFailed),
                vec!["snapshot", "protected"],
                vec![],
                "previous",
            ),
            (
                true,
                true,
                "marker",
                Err(DeliveryError::ClipboardFailed),
                vec!["snapshot", "protected"],
                vec![],
                "previous",
            ),
            (
                true,
                true,
                "paste",
                Err(DeliveryError::InsertionFailed),
                vec!["snapshot", "protected", "paste", "restore"],
                vec![250, 150],
                "previous",
            ),
            (
                true,
                true,
                "restore",
                Ok(DeliveryOutcome::Pasted),
                vec!["snapshot", "protected", "paste", "restore"],
                vec![250, 150],
                "transcript",
            ),
        ] {
            let platform = Platform::new(failure);
            let slept = RefCell::new(vec![]);
            #[cfg(target_os = "macos")]
            perf_events.lock().unwrap().clear();
            let result = deliver(
                &platform,
                |d| {
                    slept.borrow_mut().push(d.as_millis());
                    #[cfg(target_os = "macos")]
                    if d == Duration::from_millis(150) {
                        let timeout = if matches!(expected, Ok(DeliveryOutcome::Pasted)) {
                            Duration::from_secs(2)
                        } else {
                            Duration::from_millis(60)
                        };
                        let deadline = Instant::now() + timeout;
                        while Instant::now() < deadline {
                            if perf_events
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|line| line.starts_with("perf sample_us="))
                            {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        perf_events.lock().unwrap().push("restore_wait".to_owned());
                    }
                },
                "transcript",
                paste,
                restore,
            );
            assert_eq!(result, expected, "{failure}/{paste}/{restore}");
            let clipboard = platform.0.borrow();
            assert_eq!(clipboard.calls, calls, "{failure}");
            assert_eq!(*slept.borrow(), waits, "{failure}");
            assert_eq!(clipboard.text, text, "{failure}");
            #[cfg(target_os = "macos")]
            {
                if expected.is_ok() {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if perf_events
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|line| line.starts_with("perf sample_us="))
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if calls.contains(&"restore") {
                        // Allow any buggy post-restore mark to flush before asserting order.
                        std::thread::sleep(Duration::from_millis(40));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(60));
                }
                let observed: Vec<&'static str> = perf_events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(|entry| match entry.as_str() {
                        "restore_wait" => Some("restore_wait"),
                        line if line.starts_with("perf copy_us=") => Some("perf_copy"),
                        line if line.starts_with("perf paste_us=") => Some("perf_paste"),
                        _ => None,
                    })
                    .collect();
                let expected_perf: Vec<&'static str> = match (&expected, calls.contains(&"restore"))
                {
                    (Ok(DeliveryOutcome::Copied), _) => vec!["perf_copy"],
                    (Ok(DeliveryOutcome::Pasted), true) => vec!["perf_paste", "restore_wait"],
                    (Ok(DeliveryOutcome::Pasted), false) => vec!["perf_paste"],
                    (Err(_), true) => vec!["restore_wait"],
                    (Err(_), false) => vec![],
                };
                assert_eq!(
                    observed, expected_perf,
                    "perf order for {failure}/{paste}/{restore}"
                );
            }
        }
    }

    // Keep: even an identical external copy changes ownership; text equality alone is insufficient.
    #[test]
    fn transcript_delivery_preserves_newer_copies() {
        for external in ["different", "transcript"] {
            let platform = Platform::new("");
            let sleep = |duration| {
                if duration == Duration::from_millis(150) {
                    let mut clipboard = platform.0.borrow_mut();
                    clipboard.text = external.into();
                    clipboard.generation += 1;
                }
            };
            assert_eq!(
                deliver(&platform, sleep, "transcript", true, true),
                Ok(DeliveryOutcome::Pasted)
            );
            assert_eq!(platform.0.borrow().text, external);
        }
        assert!(!crate::platform::clipboard_is_owned(
            1,
            1,
            "transcript",
            "changed"
        ));
    }

    // Keep: explicit copy and deliveries share one process lock, including cleanup waits.
    #[test]
    fn transcript_delivery_serializes_copy_and_releases_after_failure() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let delivery = std::thread::spawn(move || {
            serialized(|| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Err::<(), _>(DeliveryError::InsertionFailed)
            })
        });
        entered_rx.recv().unwrap();
        let (copy_ready_tx, copy_ready_rx) = std::sync::mpsc::channel();
        let (copied_tx, copied_rx) = std::sync::mpsc::channel();
        let copy = std::thread::spawn(move || {
            copy_ready_tx.send(()).unwrap();
            serialized(|| copied_tx.send(()).unwrap())
        });
        copy_ready_rx.recv().unwrap();
        let premature_copy = copied_rx.recv_timeout(Duration::from_millis(30));
        release_tx.send(()).unwrap();
        assert_eq!(
            delivery.join().unwrap(),
            Ok(Err(DeliveryError::InsertionFailed))
        );
        assert_eq!(copy.join().unwrap(), Ok(()));
        assert!(
            premature_copy.is_err(),
            "copy ran before delivery cleanup finished"
        );
        copied_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    }
}
