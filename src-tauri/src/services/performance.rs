//! macOS-only deferred performance telemetry written to Echo's existing bounded debug log.
//! Producers read one gate, capture one timestamp and push into a lock-free ring; one worker
//! starts on first enable, defers while busy, samples after two quiet seconds and parks when idle.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize},
    mpsc, Arc, Mutex, OnceLock,
};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use objc2::{
    msg_send,
    rc::autoreleasepool,
    runtime::{AnyObject, Bool},
    sel,
};
use tauri::{AppHandle, Manager};

use crate::audio::DesktopAudioCapture;
use crate::services::runtime::{Activity, EchoRuntime};
use crate::services::transcript_delivery;

const RING_CAPACITY: usize = 128;
const MAX_BUFFERED_EVENTS: usize = 256;
const EVENT_LABELS: [&str; 8] = [
    "key", "start", "pcm", "stop", "copy", "paste", "piece", "partial",
];
const SAMPLE_LABELS: [&str; 3] = ["host_bytes", "overlay_bytes", "dashboard_bytes"];
const KIND_KEY: u8 = 0;
const KIND_START: u8 = 1;
const KIND_PCM: u8 = 2;
const KIND_STOP: u8 = 3;
const KIND_COPY: u8 = 4;
const KIND_PASTE: u8 = 5;
const KIND_PIECE: u8 = 6;
const KIND_PARTIAL: u8 = 7;

static GLOBAL: PerfController = PerfController {
    worker: OnceLock::new(),
    setting: Mutex::new(None),
};

#[derive(Clone, Copy)]
struct PerfEvent {
    tag: u64,
    us: u64,
    ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BusyState {
    Busy,
    Idle(Option<Instant>),
    Unavailable,
}

struct WorkerHooks {
    activity: Box<dyn Fn() -> BusyState + Send>,
    sample_memory: Box<dyn Fn() -> [Option<u64>; 3] + Send>,
    write_line: Box<dyn Fn(&str) + Send>,
}

#[derive(Default)]
struct RingSlot {
    seq: AtomicUsize,
    tag: AtomicU64,
    us: AtomicU64,
    ms: AtomicU64,
}

struct EventRing {
    slots: Box<[RingSlot; RING_CAPACITY]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl EventRing {
    fn new() -> Self {
        Self {
            slots: Box::new(std::array::from_fn(|seq| RingSlot {
                seq: AtomicUsize::new(seq),
                ..Default::default()
            })),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn try_push(&self, event: PerfEvent) -> bool {
        let mut pos = self.head.load(Relaxed);
        loop {
            let slot = &self.slots[pos & (RING_CAPACITY - 1)];
            let diff = slot.seq.load(Acquire).wrapping_sub(pos) as isize;
            if diff < 0 {
                return false;
            }
            let next = pos.wrapping_add(1);
            if diff == 0
                && self
                    .head
                    .compare_exchange_weak(pos, next, Relaxed, Relaxed)
                    .is_ok()
            {
                slot.tag.store(event.tag, Relaxed);
                slot.us.store(event.us, Relaxed);
                slot.ms.store(event.ms, Relaxed);
                slot.seq.store(next, SeqCst);
                return true;
            }
            pos = self.head.load(Relaxed);
        }
    }

    fn try_pop(&self) -> Option<PerfEvent> {
        let pos = self.tail.load(Relaxed);
        let slot = &self.slots[pos & (RING_CAPACITY - 1)];
        let next = pos.wrapping_add(1);
        if slot.seq.load(Acquire) != next {
            return None;
        }
        let event = PerfEvent {
            tag: slot.tag.load(Relaxed),
            us: slot.us.load(Relaxed),
            ms: slot.ms.load(Relaxed),
        };
        self.tail.store(next, Relaxed);
        slot.seq.store(pos.wrapping_add(RING_CAPACITY), Release);
        Some(event)
    }

    fn is_empty_seqcst(&self) -> bool {
        let pos = self.tail.load(Relaxed);
        self.slots[pos & (RING_CAPACITY - 1)].seq.load(SeqCst) != pos.wrapping_add(1)
    }
}

struct WorkerChannel {
    origin: Instant,
    state: AtomicU64,
    ring: EventRing,
    // Bit 0 is 1 while parked; upper bits count completed park cycles.
    park_state: AtomicU64,
    thread: OnceLock<Thread>,
}

impl WorkerChannel {
    fn elapsed_us(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_micros()).unwrap_or(u64::MAX)
    }
}

struct PerfController {
    worker: OnceLock<Arc<WorkerChannel>>,
    setting: Mutex<Option<u64>>,
}

impl PerfController {
    fn apply_with(
        &self,
        revision: u64,
        enabled: bool,
        make_hooks: impl FnOnce() -> WorkerHooks,
        timing: (Duration, Duration),
    ) -> bool {
        let Ok(mut last_revision) = self.setting.lock() else {
            return false;
        };
        if last_revision.is_some_and(|cur| cur >= revision) {
            return false;
        }
        *last_revision = Some(revision);
        let current = self
            .worker
            .get()
            .map_or(0, |worker| worker.state.load(SeqCst));
        if (current & 1 == 1) == enabled {
            return false;
        }
        let encoded = ((current >> 1).saturating_add(1) << 1) | u64::from(enabled);
        if let Some(worker) = self.worker.get() {
            worker.state.store(encoded, SeqCst);
            if let Some(thread) = worker.thread.get() {
                thread.unpark();
            }
        } else {
            let channel = Arc::new(WorkerChannel {
                origin: Instant::now(),
                state: AtomicU64::new(encoded),
                ring: EventRing::new(),
                park_state: AtomicU64::new(0),
                thread: OnceLock::new(),
            });
            let worker = Arc::clone(&channel);
            let hooks = make_hooks();
            let Ok(handle) = thread::Builder::new()
                .name("echo-perf".into())
                .spawn(move || run_worker(worker, hooks, timing.0, timing.1))
            else {
                return false;
            };
            let _ = channel.thread.set(handle.thread().clone());
            let _ = self.worker.set(channel);
        }
        true
    }

    fn mark(&self, kind: u8, at: Option<Instant>, duration_ms: u64) {
        let Some(worker) = self.worker.get() else {
            return;
        };
        let state = worker.state.load(Acquire);
        if state & 1 == 0 {
            return;
        }
        let event = PerfEvent {
            tag: ((state >> 1) << 3) | u64::from(kind),
            us: worker.elapsed_us(at.unwrap_or_else(Instant::now)),
            ms: duration_ms,
        };
        if worker.ring.try_push(event) {
            let p = worker.park_state.load(SeqCst);
            if p & 1 == 1
                && worker
                    .park_state
                    .compare_exchange(p, p + 1, SeqCst, Relaxed)
                    .is_ok()
            {
                if let Some(thread) = worker.thread.get() {
                    thread.unpark();
                }
            }
        }
    }
}

pub fn apply_setting(app: &AppHandle, revision: u64, enabled: bool) {
    let app = app.clone();
    let timing = (Duration::from_secs(2), Duration::from_millis(500));
    GLOBAL.apply_with(
        revision,
        enabled,
        move || {
            let act_app = app.clone();
            WorkerHooks {
                activity: Box::new(move || {
                    let reserved = act_app
                        .try_state::<DesktopAudioCapture>()
                        .is_some_and(|c| c.has_reservation());
                    let runtime = act_app
                        .try_state::<EchoRuntime>()
                        .map_or(Some(Activity::Quiet(None)), |rt| rt.activity().ok());
                    combine_activity(reserved, runtime, transcript_delivery::activity())
                }),
                sample_memory: Box::new(move || {
                    let pids = [
                        i32::try_from(std::process::id())
                            .ok()
                            .and_then(positive_pid),
                        webview_pid(&app, "overlay"),
                        webview_pid(&app, "dashboard"),
                    ];
                    sample_memory_from_pids(pids, phys_footprint)
                }),
                write_line: Box::new(|line| log::info!("{line}")),
            }
        },
        timing,
    );
}

pub fn mark_key() {
    GLOBAL.mark(KIND_KEY, None, 0);
}
pub fn mark_start() {
    GLOBAL.mark(KIND_START, None, 0);
}
pub fn mark_pcm() {
    GLOBAL.mark(KIND_PCM, None, 0);
}
pub fn mark_stop(stopped_at: Instant, duration_ms: u64) {
    GLOBAL.mark(KIND_STOP, Some(stopped_at), duration_ms);
}
pub fn mark_copy() {
    GLOBAL.mark(KIND_COPY, None, 0);
}
pub fn mark_paste() {
    GLOBAL.mark(KIND_PASTE, None, 0);
}
pub fn mark_piece() {
    GLOBAL.mark(KIND_PIECE, None, 0);
}
pub fn mark_partial() {
    GLOBAL.mark(KIND_PARTIAL, None, 0);
}

fn combine_activity(reserved: bool, runtime: Option<Activity>, delivery: Activity) -> BusyState {
    match (runtime, reserved, delivery) {
        (None, _, _) => BusyState::Unavailable,
        (Some(Activity::Quiet(a)), false, Activity::Quiet(b)) => BusyState::Idle(a.max(b)),
        _ => BusyState::Busy,
    }
}

fn run_worker(worker: Arc<WorkerChannel>, hooks: WorkerHooks, quiet: Duration, recheck: Duration) {
    let mut buffered = VecDeque::new();
    let mut buffered_gen = 0;
    let mut last_us = 0u64;
    let mut sample_pending = false;

    let ready = |state: u64, buf: &mut VecDeque<PerfEvent>, last: &mut u64, sample: &mut bool| {
        if worker.state.load(Acquire) != state || !worker.ring.is_empty_seqcst() {
            return false;
        }
        match (hooks.activity)() {
            BusyState::Busy => thread::park_timeout(recheck),
            BusyState::Unavailable => {
                buf.clear();
                *last = 0;
                *sample = false;
            }
            BusyState::Idle(ended) => {
                if let Some(wait) = ended
                    .and_then(|t| quiet.checked_sub(Instant::now().saturating_duration_since(t)))
                    .filter(|wait| !wait.is_zero())
                {
                    thread::park_timeout(wait);
                    return false;
                }
                return worker.state.load(Acquire) == state && worker.ring.is_empty_seqcst();
            }
        }
        false
    };

    'outer: loop {
        let mut state = worker.state.load(Acquire);
        while let Some(event) = worker.ring.try_pop() {
            state = worker.state.load(Acquire);
            if state & 1 == 0 || (state >> 1) != buffered_gen {
                buffered.clear();
                last_us = 0;
                sample_pending = false;
                buffered_gen = state >> 1;
            }
            if state & 1 == 1 && (event.tag >> 3) == (state >> 1) {
                if buffered.len() < MAX_BUFFERED_EVENTS {
                    buffered.push_back(event);
                }
                last_us = last_us.max(event.us);
                sample_pending = true;
            }
        }
        if state & 1 == 0 || (state >> 1) != buffered_gen {
            buffered.clear();
            last_us = 0;
            sample_pending = false;
            buffered_gen = state >> 1;
        }
        if state & 1 == 0 || (buffered.is_empty() && !sample_pending) {
            park_until_woken(&worker, state);
            continue;
        }
        let since_event = Instant::now()
            .saturating_duration_since(worker.origin + Duration::from_micros(last_us));
        if since_event < quiet {
            thread::park_timeout(quiet - since_event);
            continue;
        }
        if !ready(state, &mut buffered, &mut last_us, &mut sample_pending) {
            continue;
        }
        let sample = (hooks.sample_memory)();
        let sample_us = worker.elapsed_us(Instant::now());
        while !buffered.is_empty() {
            if !ready(state, &mut buffered, &mut last_us, &mut sample_pending) {
                continue 'outer;
            }
            let event = buffered.pop_front().unwrap();
            let kind = (event.tag & 0b111) as u8;
            let mut line = format!("perf {}_us={}", EVENT_LABELS[usize::from(kind)], event.us);
            if kind == KIND_STOP {
                let _ = write!(line, " recording_ms={}", event.ms);
            }
            (hooks.write_line)(&line);
        }
        if !ready(state, &mut buffered, &mut last_us, &mut sample_pending) {
            continue;
        }
        (hooks.write_line)(&format_sample(sample_us, sample));
        sample_pending = false;
        last_us = 0;
    }
}

fn park_until_woken(worker: &WorkerChannel, observed_state: u64) {
    let p = worker.park_state.fetch_or(1, SeqCst) | 1;
    if worker.state.load(SeqCst) == observed_state && worker.ring.is_empty_seqcst() {
        thread::park();
    }
    let _ = worker
        .park_state
        .compare_exchange(p, p + 1, SeqCst, Relaxed);
}

fn format_sample(sample_us: u64, sample: [Option<u64>; 3]) -> String {
    let mut line = format!("perf sample_us={sample_us}");
    for (label, bytes) in SAMPLE_LABELS.into_iter().zip(sample) {
        if let Some(bytes) = bytes {
            let _ = write!(line, " {label}={bytes}");
        }
    }
    line
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PositivePid(i32);

pub(crate) fn positive_pid(pid: i32) -> Option<PositivePid> {
    (pid > 0).then_some(PositivePid(pid))
}

fn sample_memory_from_pids(
    pids: [Option<PositivePid>; 3],
    mut query: impl FnMut(PositivePid) -> Option<u64>,
) -> [Option<u64>; 3] {
    pids.map(|pid| pid.and_then(&mut query))
}

pub(crate) fn webview_pid(app: &AppHandle, label: &'static str) -> Option<PositivePid> {
    let (tx, rx) = mpsc::sync_channel(1);
    app.get_webview_window(label)?
        .with_webview(move |webview| {
            let pid = autoreleasepool(|_| {
                let ptr = webview.inner().cast::<AnyObject>();
                // SAFETY: `WebviewWindow::with_webview` runs on the main thread with a live
                // WKWebView pointer borrowed only inside this closure.
                unsafe { ptr.as_ref() }.and_then(query_web_process_pid)
            });
            let _ = tx.try_send(pid);
        })
        .ok()?;
    rx.recv_timeout(Duration::from_millis(250)).ok().flatten()
}

fn query_web_process_pid(view: &AnyObject) -> Option<PositivePid> {
    let selector = sel!(_webProcessIdentifier);
    // SAFETY: `view` is a live Objective-C object on the main thread implementing `NSObject`.
    let responds: Bool = unsafe { msg_send![view, respondsToSelector: selector] };
    if !responds.as_bool() {
        return None;
    }
    // SAFETY: `respondsToSelector:` confirmed `_webProcessIdentifier`, which returns `pid_t` (`i32`).
    let pid: i32 = unsafe { msg_send![view, _webProcessIdentifier] };
    positive_pid(pid)
}

#[repr(C)]
struct RusageInfoV4 {
    _uuid: [u8; 16],
    _prefix: [u64; 7],
    ri_phys_footprint: u64,
    _suffix: [u64; 27],
}

#[link(name = "proc")]
extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
}

pub(crate) fn phys_footprint(pid: PositivePid) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<RusageInfoV4>::zeroed();
    // SAFETY: `info` is an aligned, zeroed buffer matching macOS `struct rusage_info_v4` for
    // `RUSAGE_INFO_V4` (4); `proc_pid_rusage` populates it synchronously and returns 0 on success.
    if unsafe { proc_pid_rusage(pid.0, 4, info.as_mut_ptr().cast()) } != 0 {
        return None;
    }
    // SAFETY: `proc_pid_rusage` returned 0 and populated the zeroed `RusageInfoV4` struct.
    Some(unsafe { info.assume_init() }.ri_phys_footprint)
}

#[cfg(test)]
pub(crate) use tests::enable_global_for_test;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const FAST_TIMING: (Duration, Duration) =
        (Duration::from_millis(25), Duration::from_millis(10));

    fn new_controller() -> PerfController {
        PerfController {
            worker: OnceLock::new(),
            setting: Mutex::new(None),
        }
    }

    pub(crate) fn enable_global_for_test(
        revision: u64,
        quiet_period: Duration,
        write_line: impl Fn(&str) + Send + 'static,
    ) {
        GLOBAL.apply_with(
            revision,
            true,
            move || WorkerHooks {
                activity: Box::new(|| BusyState::Idle(None)),
                sample_memory: Box::new(|| [None; 3]),
                write_line: Box::new(write_line),
            },
            (quiet_period, Duration::from_millis(5)),
        );
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    fn wait_parked(controller: &PerfController) -> u64 {
        let worker = controller.worker.get().expect("worker must exist");
        assert!(
            wait_until(Duration::from_secs(1), || {
                worker.park_state.load(SeqCst) & 1 == 1
            }),
            "worker did not park"
        );
        worker.park_state.load(SeqCst)
    }

    fn assert_perf_line_allowlist(line: &str) {
        let body = line
            .strip_prefix("perf ")
            .unwrap_or_else(|| panic!("missing perf prefix: {line}"));
        let tokens: Vec<_> = body.split(' ').collect();
        assert!(!tokens.is_empty(), "empty perf line: {line}");
        for token in &tokens {
            let (key, value) = token
                .split_once('=')
                .unwrap_or_else(|| panic!("malformed token {token} in {line}"));
            assert!(
                matches!(
                    key,
                    "key_us"
                        | "start_us"
                        | "pcm_us"
                        | "piece_us"
                        | "partial_us"
                        | "stop_us"
                        | "recording_ms"
                        | "copy_us"
                        | "paste_us"
                        | "sample_us"
                        | "host_bytes"
                        | "overlay_bytes"
                        | "dashboard_bytes"
                ),
                "unexpected key {key} in {line}"
            );
            assert!(
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
                "non-numeric value {value} in {line}"
            );
            assert!(value.parse::<u64>().is_ok(), "u64 overflow in {line}");
        }
    }

    // Keep: CASE 1 + bounded logger routing (following diagnostics.rs:236-281) + numeric-only allowlist.
    #[test]
    fn ordinary_dictation_writes_ordered_perf_and_sample_lines_to_bounded_log() {
        let directory =
            std::env::temp_dir().join(format!("echo-perf-bounded-log-{}", uuid::Uuid::new_v4()));
        let (_, logger) = crate::bounded_log::dispatch(directory.join("logs"))
            .unwrap()
            .into_log();
        let logger = Arc::new(Mutex::new(Some(logger)));
        let sink_logger = Arc::clone(&logger);
        let written = Arc::new(AtomicUsize::new(0));
        let sink_written = Arc::clone(&written);

        let controller = new_controller();
        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(|| BusyState::Idle(None)),
                sample_memory: Box::new(|| [Some(11_111), Some(22_222), Some(33_333)]),
                write_line: Box::new(move |line| {
                    if let Some(logger) = sink_logger.lock().unwrap().as_ref() {
                        logger.log(
                            &log::Record::builder()
                                .level(log::Level::Info)
                                .target("echo_lib::services::performance")
                                .args(format_args!("{line}"))
                                .build(),
                        );
                    }
                    sink_written.fetch_add(1, SeqCst);
                }),
            },
            FAST_TIMING,
        ));

        controller.mark(KIND_KEY, None, 0);
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        controller.mark(KIND_STOP, Some(Instant::now()), 1_234);
        controller.mark(KIND_PASTE, None, 0);

        assert!(wait_until(Duration::from_secs(2), || {
            written.load(SeqCst) == 6
        }));
        controller.apply_with(2, false, || panic!("worker already exists"), FAST_TIMING);
        let _ = wait_parked(&controller);
        if let Some(logger) = logger.lock().unwrap().take() {
            logger.flush();
        }

        let output = fs::read_to_string(directory.join("logs/Echo.log")).unwrap();
        let lines: Vec<_> = output.lines().map(crate::bounded_log::payload).collect();
        assert_eq!(lines.len(), 6, "output:\n{output}");
        for line in &lines {
            assert_perf_line_allowlist(line);
        }
        assert!(lines[0].starts_with("perf key_us="));
        assert!(lines[1].starts_with("perf start_us="));
        assert!(lines[2].starts_with("perf pcm_us="));
        assert!(lines[3].starts_with("perf stop_us=") && lines[3].ends_with(" recording_ms=1234"));
        assert!(lines[4].starts_with("perf paste_us="));
        assert!(lines[5].starts_with("perf sample_us="));
        assert!(lines[5].ends_with(" host_bytes=11111 overlay_bytes=22222 dashboard_bytes=33333"));

        let timestamps: Vec<u64> = lines
            .iter()
            .map(|line| {
                line.split(' ')
                    .nth(1)
                    .unwrap()
                    .split_once('=')
                    .unwrap()
                    .1
                    .parse::<u64>()
                    .unwrap()
            })
            .collect();
        for pair in timestamps.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "timestamps out of order: {timestamps:?}"
            );
        }

        fs::remove_dir_all(directory).unwrap();
    }

    // Keep: CASE 4 — missing PIDs, unsupported selector, failed libproc queries omit only unavailable fields.
    #[test]
    fn missing_pids_unsupported_selector_and_failed_footprints_omit_unavailable_fields() {
        assert_eq!(std::mem::size_of::<RusageInfoV4>(), 296);
        assert_eq!(std::mem::offset_of!(RusageInfoV4, ri_phys_footprint), 72);

        let host_pid = positive_pid(i32::try_from(std::process::id()).unwrap()).unwrap();
        assert!(phys_footprint(host_pid).is_some_and(|bytes| bytes > 0));
        assert_eq!(positive_pid(0), None);
        assert_eq!(positive_pid(-1), None);
        assert_eq!(phys_footprint(PositivePid(i32::MAX)), None);

        // A real Objective-C object without `_webProcessIdentifier` must return None cleanly.
        let ns_string = objc2_foundation::NSString::from_str("echo");
        let object: &AnyObject = &ns_string;
        assert_eq!(query_web_process_pid(object), None);

        let partial =
            sample_memory_from_pids(
                [positive_pid(10), positive_pid(20), None],
                |pid| match pid.0 {
                    10 => Some(1_000),
                    20 => None,
                    _ => Some(3_000),
                },
            );
        assert_eq!(
            format_sample(500, partial),
            "perf sample_us=500 host_bytes=1000"
        );

        let invalid_pids = sample_memory_from_pids(
            [positive_pid(0), positive_pid(-5), positive_pid(30)],
            |pid| Some(pid.0 as u64 * 100),
        );
        assert_eq!(
            format_sample(600, invalid_pids),
            "perf sample_us=600 dashboard_bytes=3000"
        );

        let all_missing = sample_memory_from_pids([None, None, None], |_| Some(99));
        assert_eq!(format_sample(700, all_missing), "perf sample_us=700");
        assert_perf_line_allowlist(&format_sample(700, all_missing));
    }

    // Keep: CASE 5 + Amendment 4 — disabled never starts worker or writes, stale revisions are
    // rejected, disabling discards pending events, and both enabled-idle and disabled paths park
    // without periodic wakeups (observed via park_state cycle counter).
    #[test]
    fn disabled_and_stale_revisions_never_emit_and_park_without_periodic_wakeups() {
        let controller = new_controller();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let memory_samples = Arc::new(AtomicUsize::new(0));

        // Disabled from startup: no worker thread exists.
        assert!(!controller.apply_with(
            0,
            false,
            || panic!("disabled startup must not construct worker hooks"),
            FAST_TIMING,
        ));
        assert!(controller.worker.get().is_none());
        controller.mark(KIND_KEY, None, 0);
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PIECE, None, 0);
        controller.mark(KIND_PARTIAL, None, 0);
        assert!(controller.worker.get().is_none());

        // Stale revision enabling is rejected without spawning a worker.
        assert!(!controller.apply_with(
            0,
            true,
            || panic!("stale revision must not start worker"),
            FAST_TIMING,
        ));
        assert!(controller.worker.get().is_none());

        // First enable starts one worker, which immediately parks with an empty buffer.
        let sink_lines = Arc::clone(&lines);
        let samples = Arc::clone(&memory_samples);
        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(|| BusyState::Idle(None)),
                sample_memory: Box::new(move || {
                    samples.fetch_add(1, SeqCst);
                    [None; 3]
                }),
                write_line: Box::new(move |line| sink_lines.lock().unwrap().push(line.to_owned())),
            },
            (Duration::from_millis(80), Duration::from_millis(10)),
        ));
        let worker = controller.worker.get().unwrap();

        // Enabled-but-idle path: must stay parked with zero park returns.
        let enabled_idle_park = wait_parked(&controller);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            worker.park_state.load(SeqCst),
            enabled_idle_park,
            "enabled worker with empty buffer must not wake periodically"
        );

        // Queue events, then disable BEFORE quiet period elapses -> pending events discarded.
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        assert!(controller.apply_with(2, false, || panic!("worker already started"), FAST_TIMING));

        // Disabled path: must stay parked with zero park returns (longer than 500 ms recheck).
        let disabled_park = wait_parked(&controller);
        thread::sleep(Duration::from_millis(600));
        assert_eq!(
            worker.park_state.load(SeqCst),
            disabled_park,
            "disabled worker must not wake periodically"
        );
        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(memory_samples.load(SeqCst), 0);

        // Stale enable (rev 1 <= 2) stays rejected.
        assert!(!controller.apply_with(1, true, || panic!("stale"), FAST_TIMING));

        // Re-enable (rev 3) reuses the worker; unrelated rev 4 keeps pending events intact.
        assert!(controller.apply_with(3, true, || panic!("worker reused"), FAST_TIMING));
        controller.mark(KIND_COPY, None, 0);
        assert!(!controller.apply_with(4, true, || panic!("no toggle"), FAST_TIMING));

        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 2
        }));
        let recorded = lines.lock().unwrap().clone();
        assert!(recorded[0].starts_with("perf copy_us="));
        assert!(recorded[1].starts_with("perf sample_us="));

        // Post-flush enabled-but-idle path: must park again without periodic wakeups.
        let post_flush_park = wait_parked(&controller);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            worker.park_state.load(SeqCst),
            post_flush_park,
            "enabled worker must not wake periodically after flushing"
        );
        controller.apply_with(5, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: Amendment 3 + busy deferral — defers while busy, and rechecks before writing if
    // capture becomes busy during memory sampling.
    #[test]
    fn busy_state_defers_output_including_when_capture_starts_during_sampling() {
        let controller = new_controller();
        let busy = Arc::new(AtomicBool::new(true));
        let trigger_busy_in_sample = Arc::new(AtomicBool::new(true));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));

        let act_busy = Arc::clone(&busy);
        let sample_busy = Arc::clone(&busy);
        let sample_trigger = Arc::clone(&trigger_busy_in_sample);
        let sink_lines = Arc::clone(&lines);

        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(move || {
                    if act_busy.load(SeqCst) {
                        BusyState::Busy
                    } else {
                        BusyState::Idle(None)
                    }
                }),
                sample_memory: Box::new(move || {
                    if sample_trigger.swap(false, SeqCst) {
                        sample_busy.store(true, SeqCst);
                    }
                    [Some(4096), None, None]
                }),
                write_line: Box::new(move |line| sink_lines.lock().unwrap().push(line.to_owned())),
            },
            FAST_TIMING,
        ));

        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        thread::sleep(Duration::from_millis(80));
        assert!(
            lines.lock().unwrap().is_empty(),
            "must not write while busy"
        );

        // Allow sampling once; sample_memory flips busy back to true so the write must defer!
        busy.store(false, SeqCst);
        assert!(wait_until(Duration::from_secs(1), || {
            !trigger_busy_in_sample.load(SeqCst)
        }));
        thread::sleep(Duration::from_millis(60));
        assert!(
            lines.lock().unwrap().is_empty(),
            "must not write when capture became active during sampling"
        );

        // Clear busy again -> buffered events and fresh sample flush cleanly in order.
        busy.store(false, SeqCst);
        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 3
        }));
        let recorded = lines.lock().unwrap().clone();
        assert!(recorded[0].starts_with("perf start_us="));
        assert!(recorded[1].starts_with("perf pcm_us="));
        assert!(recorded[2].ends_with(" host_bytes=4096"));
        controller.apply_with(2, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: Amendment 6 — poisoned runtime lock drops buffered events and parks without retrying.
    #[test]
    fn poisoned_runtime_lock_drops_buffered_events_and_parks_without_retrying() {
        let poisoned_runtime = EchoRuntime::default();
        poisoned_runtime.poison_lock();
        assert_eq!(
            combine_activity(
                false,
                poisoned_runtime.activity().ok(),
                Activity::Quiet(None)
            ),
            BusyState::Unavailable
        );
        assert_eq!(
            combine_activity(true, poisoned_runtime.activity().ok(), Activity::Running),
            BusyState::Unavailable
        );

        let controller = new_controller();
        let use_poisoned = Arc::new(AtomicBool::new(true));
        let poison_during_sample = Arc::new(AtomicBool::new(false));
        let activity_checks = Arc::new(AtomicUsize::new(0));
        let memory_samples = Arc::new(AtomicUsize::new(0));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));

        let act_poisoned = Arc::clone(&use_poisoned);
        let act_checks = Arc::clone(&activity_checks);
        let act_runtime = poisoned_runtime.clone();
        let sample_poison = Arc::clone(&poison_during_sample);
        let sample_use_poisoned = Arc::clone(&use_poisoned);
        let sample_count = Arc::clone(&memory_samples);
        let sink_lines = Arc::clone(&lines);

        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(move || {
                    act_checks.fetch_add(1, SeqCst);
                    let runtime = if act_poisoned.load(SeqCst) {
                        act_runtime.activity().ok()
                    } else {
                        Some(Activity::Quiet(None))
                    };
                    combine_activity(false, runtime, Activity::Quiet(None))
                }),
                sample_memory: Box::new(move || {
                    sample_count.fetch_add(1, SeqCst);
                    if sample_poison.swap(false, SeqCst) {
                        sample_use_poisoned.store(true, SeqCst);
                    }
                    [None; 3]
                }),
                write_line: Box::new(move |line| sink_lines.lock().unwrap().push(line.to_owned())),
            },
            FAST_TIMING,
        ));
        let worker = controller.worker.get().unwrap();

        // Buffer events while runtime lock is poisoned: must drop and park without timer retries.
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        assert!(wait_until(Duration::from_secs(1), || {
            activity_checks.load(SeqCst) >= 1
        }));
        let parked_after_poison = wait_parked(&controller);
        let checks_when_parked = activity_checks.load(SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            worker.park_state.load(SeqCst),
            parked_after_poison,
            "worker must stay parked when runtime lock is poisoned"
        );
        assert_eq!(
            activity_checks.load(SeqCst),
            checks_when_parked,
            "worker must not retry activity on a timer after poisoned lock"
        );
        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(memory_samples.load(SeqCst), 0);

        // Restore healthy activity and push one Copy: earlier Start/Pcm must already be dropped.
        use_poisoned.store(false, SeqCst);
        controller.mark(KIND_COPY, None, 0);
        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 2
        }));
        let recorded = lines.lock().unwrap().clone();
        assert!(recorded[0].starts_with("perf copy_us="));
        assert!(recorded[1].starts_with("perf sample_us="));

        // If runtime becomes poisoned during sampling, the post-sample check drops and parks too.
        poison_during_sample.store(true, SeqCst);
        controller.mark(KIND_PASTE, None, 0);
        assert!(wait_until(Duration::from_secs(1), || {
            !poison_during_sample.load(SeqCst)
        }));
        let parked_after_sample_poison = wait_parked(&controller);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(worker.park_state.load(SeqCst), parked_after_sample_poison);
        assert_eq!(lines.lock().unwrap().len(), 2);

        controller.apply_with(2, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: CASE 6 + bounded overflow — unpaired boundaries keep arrival order and overflow drops cleanly.
    #[test]
    fn unpaired_events_preserve_arrival_order_and_ring_drops_overflow() {
        let ring = EventRing::new();
        for index in 0..(RING_CAPACITY + 16) {
            let pushed = ring.try_push(PerfEvent {
                tag: (1 << 3) | u64::from(KIND_START),
                us: index as u64,
                ms: 0,
            });
            assert_eq!(pushed, index < RING_CAPACITY);
        }
        for index in 0..RING_CAPACITY {
            assert_eq!(ring.try_pop().unwrap().us, index as u64);
        }
        assert!(ring.try_pop().is_none());

        let controller = new_controller();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_lines = Arc::clone(&lines);
        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(|| BusyState::Idle(None)),
                sample_memory: Box::new(|| [None; 3]),
                write_line: Box::new(move |line| sink_lines.lock().unwrap().push(line.to_owned())),
            },
            FAST_TIMING,
        ));
        controller.mark(KIND_KEY, None, 0);
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        // Cancelled first attempt, rapid second attempt completes with copy-only.
        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        controller.mark(KIND_STOP, Some(Instant::now()), 420);
        controller.mark(KIND_COPY, None, 0);

        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 8
        }));
        let recorded = lines.lock().unwrap().clone();
        let prefixes: Vec<_> = recorded
            .iter()
            .map(|line| line.split('=').next().unwrap())
            .collect();
        assert_eq!(
            prefixes,
            vec![
                "perf key_us",
                "perf start_us",
                "perf pcm_us",
                "perf start_us",
                "perf pcm_us",
                "perf stop_us",
                "perf copy_us",
                "perf sample_us",
            ]
        );
        controller.apply_with(2, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: Amendment 7 (F3) — sink-triggered capture start defers remaining lines until next
    // quiet period with a fresh sample, and sink-triggered disable discards all remaining lines.
    #[test]
    fn write_sink_transition_defers_remaining_lines_on_busy_and_discards_on_disable() {
        let controller = Arc::new(new_controller());
        let busy = Arc::new(AtomicBool::new(false));
        let settled_at = Arc::new(Mutex::new(None::<Instant>));
        let trigger_busy = Arc::new(AtomicBool::new(true));
        let sample_calls = Arc::new(AtomicUsize::new(0));
        let lines = Arc::new(Mutex::new(Vec::<(Instant, String)>::new()));
        let quiet = Duration::from_millis(80);

        let act_busy = Arc::clone(&busy);
        let act_settled = Arc::clone(&settled_at);
        let samples = Arc::clone(&sample_calls);
        let sink_busy = Arc::clone(&busy);
        let sink_trigger = Arc::clone(&trigger_busy);
        let sink_lines = Arc::clone(&lines);

        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(move || {
                    if act_busy.load(SeqCst) {
                        BusyState::Busy
                    } else {
                        BusyState::Idle(*act_settled.lock().unwrap())
                    }
                }),
                sample_memory: Box::new(move || {
                    let n = samples.fetch_add(1, SeqCst) as u64 + 1;
                    [Some(n * 1_000), None, None]
                }),
                write_line: Box::new(move |line| {
                    sink_lines
                        .lock()
                        .unwrap()
                        .push((Instant::now(), line.to_owned()));
                    if sink_trigger.swap(false, SeqCst) {
                        sink_busy.store(true, SeqCst);
                    }
                }),
            },
            (quiet, Duration::from_millis(10)),
        ));

        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);
        controller.mark(KIND_STOP, Some(Instant::now()), 150);

        assert!(wait_until(Duration::from_secs(2), || {
            !lines.lock().unwrap().is_empty()
        }));
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            lines.lock().unwrap().len(),
            1,
            "capture start during first write must stop remaining lines and sample"
        );

        // Capture settles now: remaining lines must wait for the full quiet period.
        let settled = Instant::now();
        *settled_at.lock().unwrap() = Some(settled);
        busy.store(false, SeqCst);

        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 4
        }));
        let recorded = lines.lock().unwrap().clone();
        let deadline = settled + quiet;
        for (written_at, line) in &recorded[1..] {
            assert!(
                *written_at >= deadline,
                "deferred line {line} flushed {:?} before quiet deadline",
                deadline.saturating_duration_since(*written_at)
            );
        }
        assert!(recorded[0].1.starts_with("perf start_us="));
        assert!(recorded[1].1.starts_with("perf pcm_us="));
        assert!(
            recorded[2].1.starts_with("perf stop_us=")
                && recorded[2].1.ends_with(" recording_ms=150")
        );
        assert!(recorded[3].1.ends_with(" host_bytes=2000"));
        assert_eq!(sample_calls.load(SeqCst), 2);
        controller.apply_with(2, false, || panic!("worker reused"), FAST_TIMING);

        // Second scenario: disable landing during first write must discard remaining lines forever.
        let disable_controller = Arc::new(new_controller());
        let disable_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let trigger_disable = Arc::new(AtomicBool::new(true));

        let sink_controller = Arc::clone(&disable_controller);
        let sink_disable_lines = Arc::clone(&disable_lines);
        let sink_disable_trigger = Arc::clone(&trigger_disable);

        assert!(disable_controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(|| BusyState::Idle(None)),
                sample_memory: Box::new(|| [Some(5_000), None, None]),
                write_line: Box::new(move |line| {
                    sink_disable_lines.lock().unwrap().push(line.to_owned());
                    if sink_disable_trigger.swap(false, SeqCst) {
                        sink_controller.apply_with(
                            2,
                            false,
                            || panic!("worker reused"),
                            FAST_TIMING,
                        );
                    }
                }),
            },
            FAST_TIMING,
        ));

        disable_controller.mark(KIND_START, None, 0);
        disable_controller.mark(KIND_PCM, None, 0);
        disable_controller.mark(KIND_STOP, Some(Instant::now()), 250);

        assert!(wait_until(Duration::from_secs(2), || {
            !disable_lines.lock().unwrap().is_empty()
        }));
        let _ = wait_parked(&disable_controller);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            disable_lines.lock().unwrap().len(),
            1,
            "disable during first write must prevent remaining lines and sample"
        );
        // Re-enabling without new marks must never resurrect discarded lines.
        assert!(disable_controller.apply_with(3, true, || panic!("worker reused"), FAST_TIMING));
        thread::sleep(Duration::from_millis(80));
        assert_eq!(disable_lines.lock().unwrap().len(), 1);
        disable_controller.apply_with(4, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: Amendment 7 (F5) — work settling during sampling (Idle(Some(ended)) without a mark)
    // restarts the quiet wait and takes a fresh sample before writing.
    #[test]
    fn work_settling_during_sampling_restarts_quiet_wait_and_resamples() {
        let controller = new_controller();
        let settled_at = Arc::new(Mutex::new(None::<Instant>));
        let sample_calls = Arc::new(AtomicUsize::new(0));
        let lines = Arc::new(Mutex::new(Vec::<(Instant, String)>::new()));
        let quiet = Duration::from_millis(80);

        let act_settled = Arc::clone(&settled_at);
        let sample_settled = Arc::clone(&settled_at);
        let samples = Arc::clone(&sample_calls);
        let sink_lines = Arc::clone(&lines);

        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(move || BusyState::Idle(*act_settled.lock().unwrap())),
                sample_memory: Box::new(move || {
                    let n = samples.fetch_add(1, SeqCst) as u64 + 1;
                    if n == 1 {
                        *sample_settled.lock().unwrap() = Some(Instant::now());
                    }
                    [Some(n * 1_000), None, None]
                }),
                write_line: Box::new(move |line| {
                    sink_lines
                        .lock()
                        .unwrap()
                        .push((Instant::now(), line.to_owned()));
                }),
            },
            (quiet, Duration::from_millis(10)),
        ));

        controller.mark(KIND_START, None, 0);
        controller.mark(KIND_PCM, None, 0);

        assert!(wait_until(Duration::from_secs(2), || {
            lines.lock().unwrap().len() == 3
        }));
        let settled = settled_at
            .lock()
            .unwrap()
            .expect("first sample must record settlement instant");
        let deadline = settled + quiet;
        let recorded = lines.lock().unwrap().clone();
        assert_eq!(sample_calls.load(SeqCst), 2, "must resample after deferral");
        for (written_at, line) in &recorded {
            assert!(
                *written_at >= deadline,
                "line {line} flushed {:?} before settlement quiet deadline",
                deadline.saturating_duration_since(*written_at)
            );
        }
        assert!(recorded[0].1.starts_with("perf start_us="));
        assert!(recorded[1].1.starts_with("perf pcm_us="));
        assert!(
            recorded[2].1.ends_with(" host_bytes=2000"),
            "must emit resampled memory, got: {}",
            recorded[2].1
        );
        controller.apply_with(2, false, || panic!("worker reused"), FAST_TIMING);
    }

    // Keep: Amendment 8 (F4) — disable, enable, mark in that order must never discard the fresh
    // post-enable mark even while the worker is draining stale events.
    #[test]
    fn disable_then_enable_then_mark_preserves_fresh_event_and_discards_stale() {
        let controller = new_controller();
        let hold_activity = Arc::new(AtomicBool::new(false));
        let in_activity = Arc::new(AtomicBool::new(false));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));

        let act_hold = Arc::clone(&hold_activity);
        let act_in = Arc::clone(&in_activity);
        let sink_lines = Arc::clone(&lines);

        let timing = (Duration::from_millis(10), Duration::from_millis(5));
        assert!(controller.apply_with(
            1,
            true,
            move || WorkerHooks {
                activity: Box::new(move || {
                    if act_hold.load(SeqCst) {
                        act_in.store(true, SeqCst);
                        while act_hold.load(SeqCst) {
                            thread::yield_now();
                        }
                        act_in.store(false, SeqCst);
                    }
                    BusyState::Idle(None)
                }),
                sample_memory: Box::new(|| [None; 3]),
                write_line: Box::new(move |line| sink_lines.lock().unwrap().push(line.to_owned())),
            },
            timing,
        ));

        let mut rev = 1u64;
        for round in 0..24 {
            // Pause worker inside activity, queue stale events in the ring, commit disable before
            // releasing the worker so pre-disable events cannot flush legitimately, then exercise
            // both the disabled-branch drain (even rounds) and enabled-branch drain (odd rounds)
            // against a disable -> enable -> mark sequence.
            hold_activity.store(true, SeqCst);
            controller.mark(KIND_START, None, 0);
            assert!(wait_until(Duration::from_secs(1), || {
                in_activity.load(SeqCst)
            }));
            for _ in 0..80 {
                controller.mark(KIND_PCM, None, 0);
            }
            rev += 1;
            assert!(controller.apply_with(rev, false, || panic!("worker reused"), timing));
            if round % 2 == 0 {
                hold_activity.store(false, SeqCst);
                rev += 1;
                assert!(controller.apply_with(rev, true, || panic!("worker reused"), timing));
                controller.mark(KIND_COPY, None, 0);
            } else {
                rev += 1;
                assert!(controller.apply_with(rev, true, || panic!("worker reused"), timing));
                if round % 4 == 1 {
                    controller.mark(KIND_COPY, None, 0);
                    hold_activity.store(false, SeqCst);
                } else {
                    hold_activity.store(false, SeqCst);
                    controller.mark(KIND_COPY, None, 0);
                }
            }

            assert!(
                wait_until(Duration::from_secs(1), || {
                    lines.lock().unwrap().len() >= 2
                }),
                "round {round}: fresh post-enable mark was lost"
            );
            let recorded: Vec<String> = std::mem::take(&mut *lines.lock().unwrap());
            assert!(
                recorded
                    .iter()
                    .all(|l| !l.starts_with("perf start_us=") && !l.starts_with("perf pcm_us=")),
                "round {round}: stale pre-disable event leaked: {recorded:?}"
            );
            assert_eq!(recorded.len(), 2, "round {round}: {recorded:?}");
            assert!(recorded[0].starts_with("perf copy_us="));
            assert!(recorded[1].starts_with("perf sample_us="));
        }

        rev += 1;
        controller.apply_with(rev, false, || panic!("worker reused"), timing);
    }
}
