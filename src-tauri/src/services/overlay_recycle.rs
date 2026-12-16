//! macOS-only overlay web-process recycle backstop.
//! One worker thread parks until a dictation is noted, waits for Echo to become idle,
//! reads the overlay web-process physical footprint once, and arms only when at or above
//! `RECYCLE_THRESHOLD_BYTES`. While armed it polls every 30 seconds and requests a reload
//! only when Echo is idle, every online display is asleep, input has been idle for 60
//! seconds, `MIN_INTERVAL` has passed since the last request, and a confirming read is
//! still at or above the threshold.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter};

use crate::services::performance;
use crate::services::updater::IdleGate;

const RECYCLE_EVENT: &str = "echo-overlay-recycle";
/// Set to `None` to disable the backstop without starting a worker thread.
const RECYCLE_THRESHOLD_BYTES: Option<u64> = Some(500 * 1024 * 1024);
const MIN_INTERVAL: Duration = Duration::from_secs(60 * 60);
const AWAY: Duration = Duration::from_secs(60);
const ARMED_POLL: Duration = Duration::from_secs(30);
const IDLE_POLL: Duration = Duration::from_secs(1);
const AFTER_READ_DELAY: Duration = Duration::from_secs(10);

const CG_ERROR_SUCCESS: i32 = 0;
const CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        online_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayIsAsleep(display: u32) -> u32;
    fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
}

static GLOBAL: RecycleController = RecycleController::new();

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    PendingArmRead,
    Armed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Observation {
    now: Instant,
    dictation_noted: bool,
    is_idle: bool,
    displays_asleep: bool,
    input_idle: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepOutcome {
    Park,
    WaitIdle,
    WaitArmed,
    RequestRecycle { before_bytes: u64 },
}

#[derive(Clone, Copy)]
struct WorkerTiming {
    idle_poll: Duration,
    armed_poll: Duration,
    after_delay: Duration,
}

struct WorkerHooks {
    now: Box<dyn Fn() -> Instant + Send>,
    is_idle: Box<dyn Fn(Instant) -> bool + Send>,
    displays_asleep: Box<dyn Fn() -> bool + Send>,
    input_idle: Box<dyn Fn() -> Option<Duration> + Send>,
    read_footprint: Box<dyn FnMut() -> Option<u64> + Send>,
    emit_recycle: Box<dyn FnMut() -> bool + Send>,
    write_line: Box<dyn FnMut(&str) + Send>,
}

struct WorkerSignal {
    dictation_noted: AtomicBool,
    thread: OnceLock<Thread>,
}

struct RecycleController {
    worker: OnceLock<Arc<WorkerSignal>>,
}

impl RecycleController {
    const fn new() -> Self {
        Self {
            worker: OnceLock::new(),
        }
    }

    fn start_with(
        &self,
        threshold: Option<u64>,
        timing: WorkerTiming,
        make_hooks: impl FnOnce() -> WorkerHooks,
    ) -> bool {
        let Some(threshold) = threshold else {
            return false;
        };
        if self.worker.get().is_some() {
            return false;
        }
        let signal = Arc::new(WorkerSignal {
            dictation_noted: AtomicBool::new(false),
            thread: OnceLock::new(),
        });
        let worker_signal = Arc::clone(&signal);
        let hooks = make_hooks();
        let Ok(handle) = thread::Builder::new()
            .name("echo-overlay-recycle".into())
            .spawn(move || run_worker(worker_signal, threshold, timing, hooks))
        else {
            return false;
        };
        let _ = signal.thread.set(handle.thread().clone());
        let _ = self.worker.set(signal);
        true
    }

    fn note_dictation(&self) {
        if let Some(signal) = self.worker.get() {
            signal.dictation_noted.store(true, Ordering::SeqCst);
            if let Some(thread) = signal.thread.get() {
                thread.unpark();
            }
        }
    }
}

struct RecycleState {
    threshold: u64,
    phase: Phase,
    last_recycle: Option<Instant>,
}

impl RecycleState {
    fn new(threshold: u64) -> Self {
        Self {
            threshold,
            phase: Phase::Idle,
            last_recycle: None,
        }
    }

    fn interval_elapsed(&self, now: Instant) -> bool {
        self.last_recycle
            .is_none_or(|last| now.saturating_duration_since(last) >= MIN_INTERVAL)
    }

    fn can_request(&self, obs: Observation) -> bool {
        let away = obs.displays_asleep && obs.input_idle.is_some_and(|idle| idle >= AWAY);
        obs.is_idle && away && self.interval_elapsed(obs.now)
    }

    fn step(
        &mut self,
        obs: Observation,
        mut read_footprint: impl FnMut() -> Option<u64>,
    ) -> StepOutcome {
        if obs.dictation_noted {
            self.phase = Phase::PendingArmRead;
        }
        match self.phase {
            Phase::Idle => StepOutcome::Park,
            Phase::PendingArmRead => {
                if !obs.is_idle {
                    return StepOutcome::WaitIdle;
                }
                match read_footprint() {
                    Some(bytes) if bytes >= self.threshold => {
                        self.phase = Phase::Armed;
                        StepOutcome::WaitArmed
                    }
                    _ => {
                        self.phase = Phase::Idle;
                        StepOutcome::Park
                    }
                }
            }
            Phase::Armed => {
                if !self.can_request(obs) {
                    return StepOutcome::WaitArmed;
                }
                match read_footprint() {
                    Some(before_bytes) if before_bytes >= self.threshold => {
                        self.phase = Phase::Idle;
                        self.last_recycle = Some(obs.now);
                        StepOutcome::RequestRecycle { before_bytes }
                    }
                    _ => {
                        self.phase = Phase::Idle;
                        StepOutcome::Park
                    }
                }
            }
        }
    }
}

pub fn start(app: &AppHandle) {
    let app = app.clone();
    let timing = WorkerTiming {
        idle_poll: IDLE_POLL,
        armed_poll: ARMED_POLL,
        after_delay: AFTER_READ_DELAY,
    };
    GLOBAL.start_with(RECYCLE_THRESHOLD_BYTES, timing, move || {
        // Read idle state only; never call `try_close`, which sets the update install barrier.
        let gate = IdleGate::for_app(&app);
        let footprint_app = app.clone();
        let emit_app = app;
        WorkerHooks {
            now: Box::new(Instant::now),
            is_idle: Box::new(move |now| gate.is_idle_at(now)),
            displays_asleep: Box::new(all_online_displays_asleep),
            input_idle: Box::new(input_idle_duration),
            read_footprint: Box::new(move || overlay_footprint(&footprint_app)),
            emit_recycle: Box::new(move || emit_app.emit_to("overlay", RECYCLE_EVENT, ()).is_ok()),
            write_line: Box::new(|line| log::info!("{line}")),
        }
    });
}

pub fn note_dictation() {
    GLOBAL.note_dictation();
}

fn run_worker(
    signal: Arc<WorkerSignal>,
    threshold: u64,
    timing: WorkerTiming,
    mut hooks: WorkerHooks,
) {
    let mut state = RecycleState::new(threshold);
    loop {
        if state.phase == Phase::Idle && !signal.dictation_noted.load(Ordering::SeqCst) {
            thread::park();
            continue;
        }
        let dictation_noted = signal.dictation_noted.swap(false, Ordering::SeqCst);
        let now = (hooks.now)();
        let is_idle = (hooks.is_idle)(now);
        let (displays_asleep, input_idle) = if !dictation_noted
            && is_idle
            && state.phase == Phase::Armed
            && state.interval_elapsed(now)
        {
            ((hooks.displays_asleep)(), (hooks.input_idle)())
        } else {
            (false, None)
        };
        let outcome = state.step(
            Observation {
                now,
                dictation_noted,
                is_idle,
                displays_asleep,
                input_idle,
            },
            &mut *hooks.read_footprint,
        );
        match outcome {
            StepOutcome::Park => {}
            StepOutcome::WaitIdle => {
                if !signal.dictation_noted.load(Ordering::SeqCst) {
                    thread::park_timeout(timing.idle_poll);
                }
            }
            StepOutcome::WaitArmed => {
                if !signal.dictation_noted.load(Ordering::SeqCst) {
                    thread::park_timeout(timing.armed_poll);
                }
            }
            StepOutcome::RequestRecycle { before_bytes } => {
                if (hooks.emit_recycle)() {
                    thread::sleep(timing.after_delay);
                    let after_bytes = if (hooks.is_idle)((hooks.now)()) {
                        (hooks.read_footprint)()
                    } else {
                        None
                    };
                    let line = format_recycle_line(before_bytes, after_bytes);
                    (hooks.write_line)(&line);
                }
            }
        }
    }
}

fn overlay_footprint(app: &AppHandle) -> Option<u64> {
    let pid = performance::webview_pid(app, "overlay")?;
    performance::phys_footprint(pid)
}

fn all_online_displays_asleep() -> bool {
    let mut count: u32 = 0;
    // SAFETY: Passing a null display buffer with max_displays = 0 queries only the
    // online display count into the valid `count` out-parameter.
    if unsafe { CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) } != CG_ERROR_SUCCESS {
        return false;
    }
    // No online display is not proof that the user is away; treat it as awake.
    if count == 0 {
        return false;
    }
    let capacity = count.saturating_add(4);
    let mut displays = vec![0u32; capacity as usize];
    let mut actual: u32 = 0;
    // SAFETY: `displays` has room for `capacity` display IDs and `actual` is a valid
    // out-parameter populated with the number of IDs written (at most `capacity`).
    if unsafe { CGGetOnlineDisplayList(capacity, displays.as_mut_ptr(), &mut actual) }
        != CG_ERROR_SUCCESS
    {
        return false;
    }
    if actual >= capacity {
        return false;
    }
    displays
        .into_iter()
        .take(actual as usize)
        // SAFETY: Each ID came from `CGGetOnlineDisplayList` and `CGDisplayIsAsleep` is
        // a pure CoreGraphics status query taking a display ID by value.
        .all(|display| unsafe { CGDisplayIsAsleep(display) } != 0)
}

fn input_idle_duration() -> Option<Duration> {
    // SAFETY: `CGEventSourceSecondsSinceLastEventType` is a read-only CoreGraphics query
    // taking integer enum constants by value.
    let seconds = unsafe {
        CGEventSourceSecondsSinceLastEventType(
            CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
            CG_ANY_INPUT_EVENT_TYPE,
        )
    };
    Duration::try_from_secs_f64(seconds).ok()
}

fn format_recycle_line(before_bytes: u64, after_bytes: Option<u64>) -> String {
    match after_bytes {
        Some(after_bytes) => {
            format!("perf recycle_before_bytes={before_bytes} recycle_after_bytes={after_bytes}")
        }
        None => format!("perf recycle_before_bytes={before_bytes}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    const TEST_THRESHOLD: u64 = 500 * 1024 * 1024;

    fn obs(
        now: Instant,
        dictation_noted: bool,
        is_idle: bool,
        displays_asleep: bool,
        input_idle: Option<Duration>,
    ) -> Observation {
        Observation {
            now,
            dictation_noted,
            is_idle,
            displays_asleep,
            input_idle,
        }
    }

    fn assert_numeric_recycle_line(line: &str) {
        let body = line
            .strip_prefix("perf ")
            .unwrap_or_else(|| panic!("missing perf prefix: {line}"));
        let tokens: Vec<_> = body.split(' ').collect();
        assert!(
            matches!(tokens.len(), 1 | 2),
            "expected one or two fields in {line}"
        );
        for (index, token) in tokens.iter().enumerate() {
            let (key, value) = token
                .split_once('=')
                .unwrap_or_else(|| panic!("malformed token {token} in {line}"));
            let expected_key = if index == 0 {
                "recycle_before_bytes"
            } else {
                "recycle_after_bytes"
            };
            assert_eq!(key, expected_key, "unexpected key in {line}");
            assert!(
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
                "non-numeric value {value} in {line}"
            );
            assert!(value.parse::<u64>().is_ok(), "u64 overflow in {line}");
        }
    }

    // Keep: arms only at or above threshold after Echo is idle, never reads while busy.
    #[test]
    fn arms_only_at_or_above_threshold_once_idle() {
        let t0 = Instant::now();

        for (footprint, expected_phase, expected_outcome) in [
            (None, Phase::Idle, StepOutcome::Park),
            (Some(TEST_THRESHOLD - 1), Phase::Idle, StepOutcome::Park),
            (Some(TEST_THRESHOLD), Phase::Armed, StepOutcome::WaitArmed),
            (
                Some(TEST_THRESHOLD + 1),
                Phase::Armed,
                StepOutcome::WaitArmed,
            ),
        ] {
            let mut state = RecycleState::new(TEST_THRESHOLD);
            let mut reads = 0usize;

            // Busy during dictation: must wait without reading footprint.
            let busy = state.step(obs(t0, true, false, false, Some(Duration::ZERO)), || {
                reads += 1;
                footprint
            });
            assert_eq!(busy, StepOutcome::WaitIdle);
            assert_eq!(reads, 0, "must not read footprint while busy");

            // Once idle: reads once and either arms or parks.
            let idle = state.step(
                obs(
                    t0 + Duration::from_secs(10),
                    false,
                    true,
                    false,
                    Some(Duration::from_secs(10)),
                ),
                || {
                    reads += 1;
                    footprint
                },
            );
            assert_eq!(reads, 1, "must read footprint exactly once on idle");
            assert_eq!(idle, expected_outcome);
            assert_eq!(state.phase, expected_phase);

            // If not armed, even becoming away never reads or requests.
            if expected_phase == Phase::Idle {
                let away = state.step(
                    obs(t0 + Duration::from_secs(120), false, true, true, Some(AWAY)),
                    || {
                        reads += 1;
                        Some(TEST_THRESHOLD + 100)
                    },
                );
                assert_eq!(away, StepOutcome::Park);
                assert_eq!(reads, 1, "unarmed state must not read again");
            }
        }
    }

    // Keep: once armed, never reads or requests while busy, with any display awake, or with
    // input idle under 60 s; requests once all gates hold and confirming read is still high.
    #[test]
    fn never_requests_while_busy_awake_or_recent_input() {
        let t0 = Instant::now();
        let mut state = RecycleState::new(TEST_THRESHOLD);
        let armed = state.step(obs(t0, true, true, false, Some(Duration::ZERO)), || {
            Some(TEST_THRESHOLD)
        });
        assert_eq!(armed, StepOutcome::WaitArmed);

        let blocked_cases = [
            ("busy", false, true, Some(AWAY)),
            ("display awake", true, false, Some(AWAY)),
            ("input under 60s", true, true, Some(Duration::from_secs(59))),
            ("input unreadable", true, true, None),
        ];
        let mut reads = 0usize;
        for (label, is_idle, displays_asleep, input_idle) in blocked_cases {
            let outcome = state.step(
                obs(
                    t0 + Duration::from_secs(90),
                    false,
                    is_idle,
                    displays_asleep,
                    input_idle,
                ),
                || {
                    reads += 1;
                    Some(TEST_THRESHOLD)
                },
            );
            assert_eq!(outcome, StepOutcome::WaitArmed, "{label}");
            assert_eq!(reads, 0, "{label}: must not do confirming read");
        }

        let confirm = state.step(
            obs(t0 + Duration::from_secs(90), false, true, true, Some(AWAY)),
            || {
                reads += 1;
                Some(TEST_THRESHOLD + 42)
            },
        );
        assert_eq!(reads, 1);
        assert_eq!(
            confirm,
            StepOutcome::RequestRecycle {
                before_bytes: TEST_THRESHOLD + 42
            }
        );
        assert_eq!(state.phase, Phase::Idle);
    }

    // Keep: a confirming read below threshold or unreadable disarms and parks without requesting.
    #[test]
    fn disarms_when_confirming_read_is_below_threshold_or_unreadable() {
        let t0 = Instant::now();
        for confirming in [Some(TEST_THRESHOLD - 1), None] {
            let mut state = RecycleState::new(TEST_THRESHOLD);
            assert_eq!(
                state.step(obs(t0, true, true, false, Some(Duration::ZERO)), || Some(
                    TEST_THRESHOLD
                )),
                StepOutcome::WaitArmed
            );

            let mut reads = 0usize;
            let outcome = state.step(
                obs(t0 + Duration::from_secs(90), false, true, true, Some(AWAY)),
                || {
                    reads += 1;
                    confirming
                },
            );
            assert_eq!(reads, 1);
            assert_eq!(outcome, StepOutcome::Park);
            assert_eq!(state.phase, Phase::Idle);

            // Disarmed: later away polls do not read or request without a new dictation.
            let later = state.step(
                obs(t0 + Duration::from_secs(120), false, true, true, Some(AWAY)),
                || {
                    reads += 1;
                    Some(TEST_THRESHOLD + 1)
                },
            );
            assert_eq!(later, StepOutcome::Park);
            assert_eq!(reads, 1);
        }
    }

    // Keep: at most one request per arm, none without a dictation in between, and none
    // within MIN_INTERVAL even after another dictation arms it.
    #[test]
    fn enforces_one_request_per_arm_dictation_requirement_and_min_interval() {
        let t0 = Instant::now();
        let mut state = RecycleState::new(TEST_THRESHOLD);

        // First dictation arms and recycles at t1.
        let t1 = t0 + Duration::from_secs(90);
        assert_eq!(
            state.step(obs(t0, true, true, false, Some(Duration::ZERO)), || {
                Some(TEST_THRESHOLD)
            }),
            StepOutcome::WaitArmed
        );
        assert_eq!(
            state.step(obs(t1, false, true, true, Some(AWAY)), || {
                Some(TEST_THRESHOLD)
            }),
            StepOutcome::RequestRecycle {
                before_bytes: TEST_THRESHOLD
            }
        );

        // Immediately after and even past MIN_INTERVAL, no second request without a dictation.
        let mut reads = 0usize;
        for dt in [
            Duration::from_secs(30),
            MIN_INTERVAL + Duration::from_secs(60),
        ] {
            let outcome = state.step(obs(t1 + dt, false, true, true, Some(AWAY)), || {
                reads += 1;
                Some(TEST_THRESHOLD)
            });
            assert_eq!(outcome, StepOutcome::Park);
            assert_eq!(reads, 0, "must not read or request without a dictation");
        }

        // A new dictation 10 minutes after t1 arms it, but MIN_INTERVAL blocks requests until t1 + 1 h.
        let t_dict = t1 + Duration::from_secs(600);
        assert_eq!(
            state.step(obs(t_dict, true, true, false, Some(Duration::ZERO)), || {
                Some(TEST_THRESHOLD + 10)
            }),
            StepOutcome::WaitArmed
        );
        let just_before = t1 + MIN_INTERVAL - Duration::from_secs(1);
        assert_eq!(
            state.step(obs(just_before, false, true, true, Some(AWAY)), || {
                reads += 1;
                Some(TEST_THRESHOLD + 10)
            }),
            StepOutcome::WaitArmed
        );
        assert_eq!(reads, 0, "must not confirm within MIN_INTERVAL");

        let at_interval = t1 + MIN_INTERVAL;
        assert_eq!(
            state.step(obs(at_interval, false, true, true, Some(AWAY)), || {
                reads += 1;
                Some(TEST_THRESHOLD + 20)
            }),
            StepOutcome::RequestRecycle {
                before_bytes: TEST_THRESHOLD + 20
            }
        );
        assert_eq!(reads, 1);
    }

    // Keep: None kill switch starts no worker thread and reads nothing; Some starts one worker
    // that requests once when away and writes one numeric-only log line.
    #[test]
    fn none_threshold_starts_no_thread_and_worker_emits_once_and_logs() {
        assert_eq!(MIN_INTERVAL, Duration::from_secs(3600));
        assert_eq!(AWAY, Duration::from_secs(60));
        assert_eq!(ARMED_POLL, Duration::from_secs(30));

        let disabled = RecycleController::new();
        let fast = WorkerTiming {
            idle_poll: Duration::from_millis(5),
            armed_poll: Duration::from_millis(5),
            after_delay: Duration::from_millis(10),
        };
        assert!(!disabled.start_with(None, fast, || {
            panic!("None threshold must not construct hooks or spawn a thread")
        }));
        assert!(disabled.worker.get().is_none());
        disabled.note_dictation();
        assert!(disabled.worker.get().is_none());

        let controller = RecycleController::new();
        let idle = Arc::new(AtomicBool::new(false));
        let asleep = Arc::new(AtomicBool::new(false));
        let footprints = Arc::new(Mutex::new(std::collections::VecDeque::from([
            Some(TEST_THRESHOLD + 100),
            Some(TEST_THRESHOLD + 200),
            Some(28_000_000),
        ])));
        let emits = Arc::new(AtomicUsize::new(0));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));

        let h_idle = Arc::clone(&idle);
        let h_asleep = Arc::clone(&asleep);
        let h_footprints = Arc::clone(&footprints);
        let h_emits = Arc::clone(&emits);
        let h_lines = Arc::clone(&lines);

        assert!(
            controller.start_with(Some(TEST_THRESHOLD), fast, move || WorkerHooks {
                now: Box::new(Instant::now),
                is_idle: Box::new(move |_| h_idle.load(Ordering::SeqCst)),
                displays_asleep: Box::new(move || h_asleep.load(Ordering::SeqCst)),
                input_idle: Box::new(|| Some(AWAY)),
                read_footprint: Box::new(move || h_footprints
                    .lock()
                    .unwrap()
                    .pop_front()
                    .flatten()),
                emit_recycle: Box::new(move || {
                    h_emits.fetch_add(1, Ordering::SeqCst);
                    true
                }),
                write_line: Box::new(move |line| h_lines.lock().unwrap().push(line.to_owned())),
            })
        );

        controller.note_dictation();
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(emits.load(Ordering::SeqCst), 0);

        idle.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(emits.load(Ordering::SeqCst), 0, "awake display must block");

        asleep.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && lines.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(emits.load(Ordering::SeqCst), 1);
        let recorded = lines.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_numeric_recycle_line(&recorded[0]);
        assert_eq!(
            recorded[0],
            format!(
                "perf recycle_before_bytes={} recycle_after_bytes=28000000",
                TEST_THRESHOLD + 200
            )
        );
    }

    // Keep: log line formatter emits only numeric before/after byte fields and omits unreadable after.
    #[test]
    fn recycle_log_line_is_numeric_only_and_omits_unreadable_after() {
        let with_after = format_recycle_line(524_288_000, Some(28_311_552));
        assert_eq!(
            with_after,
            "perf recycle_before_bytes=524288000 recycle_after_bytes=28311552"
        );
        assert_numeric_recycle_line(&with_after);

        let without_after = format_recycle_line(524_288_000, None);
        assert_eq!(without_after, "perf recycle_before_bytes=524288000");
        assert_numeric_recycle_line(&without_after);
    }
}
