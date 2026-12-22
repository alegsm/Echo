//! Output has no ownership of capture or its PCM. Only a generation and phase
//! published by CaptureGate authorize a cue, including while a device is opening.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(all(test, target_os = "macos"), allow(dead_code))]
mod output;
mod render;
#[cfg(windows)]
mod windows;

use render::Render;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

const FIRST_FRAME: Duration = Duration::from_millis(150);
// Longest valid asset plus a bounded allowance for output buffering.
const DRAIN: Duration = Duration::from_millis(280);

#[derive(Clone)]
struct Permit {
    active: Arc<AtomicU64>,
    key: u64,
    deadline: Instant,
    #[cfg(target_os = "macos")]
    route: u64,
}

impl Permit {
    fn current(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.route != macos::ROUTE.load(Ordering::Acquire) {
            return false;
        }
        self.active.load(Ordering::Acquire) == self.key
    }

    fn revoke(&self) {
        let _ = self
            .active
            .compare_exchange(self.key, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

pub(super) struct Cue {
    permit: Permit,
    pub(super) volume: u8,
    pub(super) input: Option<cpal::DeviceId>,
}

impl Cue {
    pub(super) fn start(&self) -> bool {
        self.input.is_some()
    }
    pub(super) fn valid(&self) -> bool {
        self.permit.current() && Instant::now() < self.permit.deadline
    }

    #[cfg(test)]
    pub(super) fn permit_current(&self) -> bool {
        self.permit.current()
    }
}

#[derive(Default)]
pub(super) struct Sounds {
    active: Arc<AtomicU64>,
    worker: OnceLock<Option<Worker>>,
    #[cfg(test)]
    pub(super) output: OnceLock<Arc<dyn Fn(Cue) + Send + Sync>>,
    #[cfg(test)]
    pub(super) stop_requested: std::sync::atomic::AtomicBool,
}

impl Sounds {
    pub(super) fn reserve(&self, generation: u64) {
        self.active.store(generation << 1, Ordering::Release);
    }

    pub(super) fn revoke(&self) {
        self.active.store(0, Ordering::Release);
    }

    pub(super) fn revoke_start(&self, generation: u64) {
        let _ =
            self.active
                .compare_exchange(generation << 1, 0, Ordering::AcqRel, Ordering::Relaxed);
    }

    pub(super) fn allow_stop(&self, generation: u64) {
        self.active.store(generation << 1 | 1, Ordering::Release);
    }

    pub(super) fn submit(&self, generation: u64, volume: u8, input: Option<cpal::DeviceId>) {
        // Observe requests synchronously, even if a later revocation wins the worker race.
        #[cfg(test)]
        if input.is_none() {
            self.stop_requested.store(true, Ordering::Relaxed);
        }
        let key = generation << 1 | u64::from(input.is_none());
        let cue = Cue {
            volume,
            input,
            permit: Permit {
                active: self.active.clone(),
                key,
                deadline: Instant::now() + FIRST_FRAME,
                #[cfg(target_os = "macos")]
                route: macos::ROUTE.load(Ordering::Acquire),
            },
        };
        if volume == 0 || !cue.valid() {
            return;
        }
        let worker = self.worker.get_or_init(|| {
            #[cfg(test)]
            let output = self.output.get().cloned();
            Worker::spawn(move |cue| {
                #[cfg(test)]
                {
                    if let Some(play) = &output {
                        play(cue);
                    }
                }
                #[cfg(not(test))]
                play(cue);
            })
        });
        if let Some(worker) = worker {
            worker.pending.replace(Some(cue));
            let _ = worker.wake.try_send(());
        }
    }

    #[cfg(test)]
    pub(super) fn started(&self) -> bool {
        self.worker.get().is_some()
    }
}

// Only the thread that swaps a pointer out owns its box. The actor never
// waits for the output worker, even if a driver stalls indefinitely.
#[derive(Default)]
struct Pending(AtomicPtr<Cue>);

impl Pending {
    fn replace(&self, next: Option<Cue>) -> Option<Cue> {
        let ptr = next.map_or(std::ptr::null_mut(), |cue| Box::into_raw(Box::new(cue)));
        let old = self.0.swap(ptr, Ordering::AcqRel);
        // SAFETY: each non-null pointer came from Box::into_raw above, and is
        // removed exactly once. Neither thread dereferences it before removal.
        (!old.is_null()).then(|| unsafe { *Box::from_raw(old) })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.replace(None);
    }
}

struct Worker {
    pending: Arc<Pending>,
    wake: mpsc::SyncSender<()>,
}

impl Worker {
    fn spawn(play: impl Fn(Cue) + Send + 'static) -> Option<Self> {
        let pending = Arc::new(Pending::default());
        let queue = pending.clone();
        let (wake, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("echo-sounds".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    if let Some(cue) = queue.replace(None).filter(Cue::valid) {
                        play(cue);
                    }
                }
            })
            .ok()?;
        Some(Self { pending, wake })
    }
}

#[cfg_attr(test, allow(dead_code))]
fn play(cue: Cue) {
    #[cfg(target_os = "macos")]
    let _ = macos::play(cue);
    #[cfg(not(target_os = "macos"))]
    let _ = output::play(cue);
}

fn drain(render: &Render, stable: impl Fn() -> bool) {
    let mut tail = None;
    while render.live(Instant::now()) {
        if !stable() {
            break;
        }
        if render.done()
            && tail.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(55)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    render.permit.revoke();
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn cue(now: Instant, volume: u8) -> Cue {
        Cue {
            volume,
            input: None,
            permit: Permit {
                active: Arc::new(AtomicU64::new(3)),
                key: 3,
                deadline: now + FIRST_FRAME,
                #[cfg(target_os = "macos")]
                route: macos::ROUTE.load(Ordering::Acquire),
            },
        }
    }

    #[test]
    fn recording_sound_renders_whole_frames_applies_gain_and_silences_revoked_output() {
        let now = Instant::now();
        let quiet = cue(now, 50);
        let render = Render::prepare(&quiet, 48000, 2).unwrap();
        let loud = Render::prepare(&cue(now, 100), 16000, 1).unwrap();
        let frames = (render::STOP.len() - 44) / 2;
        let mut reference = vec![0f32; frames];
        loud.fill(&mut reference, now);
        assert!(reference.iter().any(|s| *s != 0.));
        let mut result = vec![1f32; frames * 6 + 20];
        render.fill(&mut result[..500], now);
        render.fill(&mut result[500..], now + FIRST_FRAME);
        for (frame, sample) in result.chunks_exact(6).zip(&reference) {
            assert_eq!(frame[0], sample * 0.5);
            assert_eq!(frame[0], frame[1]);
        }
        assert!(result[frames * 6..].iter().all(|s| *s == 0.));
        assert!(render.done());

        let render = Render::prepare(&quiet, 44100, 2).unwrap();
        render.fill(&mut result, now + FIRST_FRAME);
        assert!(result.iter().all(|s| *s == 0.));
        let render = Render::prepare(&quiet, 44100, 2).unwrap();
        render.fill(&mut result[..500], now);
        render.fill(&mut result, now + FIRST_FRAME + DRAIN);
        assert!(result.iter().all(|s| *s == 0.));
        // A physical route recheck can also fail mid-buffer sequence.
        drain(&render, || false);
        result.fill(1.);
        render.fill(&mut result, now);
        assert!(result.iter().all(|s| *s == 0.));
    }

    #[test]
    fn recording_sound_stalled_open_cannot_delay_or_rearm_after_a_muted_restart() {
        let sounds = Sounds::default();
        let (tx, rx) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        assert!(sounds
            .output
            .set(Arc::new(move |cue| {
                tx.send(cue.permit.key).unwrap();
                if cue.permit.key == 3 {
                    wait.lock().unwrap().recv().unwrap();
                    assert!(!cue.valid());
                    let mut output = [1f32; 512];
                    Render::prepare(&cue, 16000, 1)
                        .unwrap()
                        .fill(&mut output, Instant::now());
                    assert_eq!(output, [0.; 512]);
                }
            }))
            .is_ok());
        sounds.allow_stop(1);
        sounds.submit(1, 50, None);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 3);
        sounds.reserve(2);
        sounds.submit(2, 0, None);
        for generation in 3..=8 {
            sounds.reserve(generation);
            sounds.allow_stop(generation);
            sounds.submit(generation, 50, None);
        }
        resume.send(()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 17);
    }
}
