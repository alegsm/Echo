use super::{AtomicBool, Engine, Ordering, Request, Reservation, Status, Supervisor};
use crate::services::helper_pipes::{self, identity, Identity};
use crate::services::local_models::{ModelId, VerifiedModel};
use std::{
    io::{self, PipeReader, PipeWriter, Read, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        mpsc::{Receiver, RecvTimeoutError},
        Arc, Condvar, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(5);
const DEADLINE: Duration = Duration::from_secs(45);
type Result<T> = std::result::Result<T, ()>;
type WorkerResult<T> = std::result::Result<T, WorkerError>;

enum WorkerError {
    Cancelled,
    Failed,
}

impl From<()> for WorkerError {
    fn from(_: ()) -> Self {
        Self::Failed
    }
}

pub(super) fn executable() -> Result<PathBuf> {
    let host = std::env::current_exe().map_err(|_| ())?;
    if !host.is_absolute() || !host.parent().is_some_and(|p| p.ends_with("Contents/MacOS")) {
        return Err(());
    }
    usable(host.with_file_name("echo-local-engine"))
}

/// `path`, if a helper can be started from it.
pub(super) fn usable(path: PathBuf) -> Result<PathBuf> {
    let m = path.symlink_metadata().map_err(|_| ())?;
    if !m.is_file()
        || m.permissions().mode() & 0o111 == 0
        || path.canonicalize().map_err(|_| ())? != path
    {
        return Err(());
    }
    Ok(path)
}

type Observer = Box<dyn Fn(Status) + Send + Sync>;

#[derive(Default)]
pub(super) struct Slot {
    state: Mutex<State>,
    reaped: Condvar,
    observer: OnceLock<Observer>,
    closing: AtomicBool,
    #[cfg(test)]
    elapsed: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    fail_spawn: AtomicBool,
}

#[derive(Default)]
struct State {
    status: Status,
    worker: Option<Resident>,
    failed_close: bool,
}

struct Resident {
    model_id: ModelId,
    next: std::sync::mpsc::SyncSender<Attempt>,
}

struct Attempt {
    reservation: Reservation,
    stopped: Arc<AtomicBool>,
    stages: Arc<Mutex<crate::storage::LocalStages>>,
    requests: Receiver<Request>,
}

// Dropping a reply or the request queue wakes the caller. On failure keep
// both alive until the worker has been reaped and its slot is free for retry.
#[derive(Default)]
struct Pending {
    active: Option<Attempt>,
    run: Option<tokio::sync::oneshot::Sender<String>>,
    finish: Option<tokio::sync::oneshot::Sender<()>>,
}

impl State {
    fn update(&mut self, state: &'static str, memory: Option<u64>) -> Status {
        let sequence = self.status.sequence + 1;
        self.status = Status {
            sequence,
            model_id: self.worker.as_ref().map(|worker| worker.model_id),
            state,
            idle_generation: (state == "idle").then_some(sequence),
            footprint_bytes: memory,
        };
        self.status
    }
}

impl Supervisor {
    #[cfg(test)]
    pub(crate) fn advance_time(&self, duration: Duration) {
        self.process
            .elapsed
            .fetch_add(duration.as_secs(), Ordering::Release);
    }

    pub(crate) fn observe(&self, observer: impl Fn(Status) + Send + Sync + 'static) {
        let _ = self.process.observer.set(Box::new(observer));
    }
}

impl Slot {
    fn now(&self) -> Instant {
        #[cfg(test)]
        return Instant::now() + Duration::from_secs(self.elapsed.load(Ordering::Acquire));
        #[cfg(not(test))]
        Instant::now()
    }

    fn spawn(&self, run: impl FnOnce() + Send + 'static) -> io::Result<thread::JoinHandle<()>> {
        #[cfg(test)]
        if self.fail_spawn.load(Ordering::Acquire) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        thread::Builder::new().name("echo-local".into()).spawn(run)
    }

    fn publish(&self, status: Status) {
        if let Some(observer) = self.observer.get() {
            observer(status);
        }
    }

    pub(super) fn status(&self) -> Status {
        self.state.lock().unwrap().status
    }

    pub(super) fn unload(
        &self,
        proof: Option<(ModelId, u64)>,
    ) -> std::result::Result<(), &'static str> {
        let mut state = self.state.lock().unwrap();
        if proof.is_some() && proof != state.status.model_id.zip(state.status.idle_generation) {
            return Err("engine_changed");
        }
        if state.worker.is_none() {
            return Ok(());
        }
        self.closing.store(true, Ordering::Release);
        let status = state.update("stopping", None);
        drop(state);
        self.publish(status);
        let (state, _) = self
            .reaped
            .wait_timeout_while(self.state.lock().unwrap(), Duration::from_secs(3), |s| {
                s.worker.is_some()
            })
            .unwrap();
        if state.worker.is_some() || state.failed_close {
            return Err("engine_shutdown_failed");
        }
        Ok(())
    }

    fn collected(&self, failed: bool) {
        let mut state = self.state.lock().unwrap();
        state.worker = None;
        state.failed_close = failed && self.closing.load(Ordering::Acquire);
        let status = state.update(if failed { "failed" } else { "stopped" }, None);
        self.reaped.notify_all();
        drop(state);
        self.publish(status);
    }
}

pub(super) fn start(engine: &Engine, reservation: &Reservation, requests: Receiver<Request>) {
    let supervisor = reservation.supervisor();
    let admission = supervisor.admission.lock().unwrap();
    if admission.closed {
        return;
    }
    let slot = &supervisor.process;
    let mut state = slot.state.lock().unwrap();
    let attempt = Attempt {
        reservation: reservation.clone(),
        stopped: engine.stopped.clone(),
        stages: engine.stages.clone(),
        requests,
    };
    if let Some(worker) = &state.worker {
        if worker.model_id != reservation.id()
            || state.status.state != "idle"
            || slot.closing.load(Ordering::Acquire)
        {
            return;
        }
        if worker.next.try_send(attempt).is_err() {
            return;
        }
        let status = state.update("running", None);
        drop(state);
        drop(admission);
        slot.publish(status);
        return;
    }
    let (worker, next) = std::sync::mpsc::sync_channel(1);
    state.worker = Some(Resident {
        model_id: reservation.id(),
        next: worker,
    });
    slot.closing.store(false, Ordering::Release);
    let status = state.update("loading", None);
    drop(state);
    drop(admission);
    slot.publish(status);
    let owner = supervisor.clone();
    if slot
        .spawn(move || {
            // Expiry must exclude new captures until the old worker has vacated its slot.
            let mut expiry = None;
            let mut pending = Pending {
                active: Some(attempt),
                ..Default::default()
            };
            let result = serve(&owner, &mut pending, &next, &mut expiry);
            owner
                .process
                .collected(matches!(result, Err(WorkerError::Failed)));
            drop(expiry);
            drop(pending);
        })
        .is_err()
    {
        slot.collected(true);
    }
}

const IDLE_LIMIT: Duration = Duration::from_secs(600);

fn serve<'a>(
    supervisor: &'a Supervisor,
    pending: &mut Pending,
    next: &Receiver<Attempt>,
    expiry: &mut Option<super::admission::Transition<'a>>,
) -> WorkerResult<()> {
    let attempt = pending.active.as_ref().ok_or(WorkerError::Failed)?;
    let slot = &supervisor.process;
    let open = || !slot.closing.load(Ordering::Acquire);
    let live = || open() && !attempt.stopped.load(Ordering::Acquire);
    #[cfg(test)]
    let path = attempt.reservation.helper().map_or_else(executable, Ok)?;
    #[cfg(not(test))]
    let path = executable()?;
    // Only classify verification as cancelled if its gate actually closed.
    let cancelled = std::cell::Cell::new(false);
    let model = attempt
        .reservation
        .verify(|| {
            cancelled.set(!live());
            !cancelled.get()
        })
        .map_err(|_| {
            if cancelled.get() {
                WorkerError::Cancelled
            } else {
                WorkerError::Failed
            }
        })?;
    if !live() {
        return Err(WorkerError::Cancelled);
    }
    let child = Child::spawn(&path, model)?;
    let start = Instant::now();
    child.exchange(
        1,
        child.descriptor.as_bytes(),
        start + DEADLINE,
        live,
        live,
        || {},
    )?;
    attempt.stages.lock().unwrap().load_ms = Some(start.elapsed().as_secs_f64() * 1000.);
    loop {
        child.check()?;
        let memory = child.memory();
        let status = slot.state.lock().unwrap().update("running", memory);
        slot.publish(status);
        child.record(pending, open, slot)?;
        pending.active = None;
        let memory = child.memory();
        let idle = {
            let mut state = slot.state.lock().unwrap();
            if !open() {
                return Err(WorkerError::Cancelled);
            }
            state.update("idle", memory)
        };
        let deadline = slot.now() + IDLE_LIMIT;
        slot.publish(idle);
        if let Some(reply) = pending.finish.take() {
            // Losing the caller after RESET does not invalidate the model.
            let _ = reply.send(());
        }
        let mut sample = Instant::now();
        loop {
            if !open() {
                return child.finish(|| true).map_err(Into::into);
            }
            match next.recv_timeout(Duration::from_millis(100)) {
                Ok(request) => {
                    pending.active = Some(request);
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => return Err(WorkerError::Failed),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if sample.elapsed() >= Duration::from_secs(2) {
                child.check()?;
                let memory = child.memory();
                let mut state = slot.state.lock().unwrap();
                if state.status.idle_generation == idle.idle_generation
                    && state.status.footprint_bytes != memory
                {
                    state.status.sequence += 1;
                    state.status.footprint_bytes = memory;
                    let status = state.status;
                    drop(state);
                    slot.publish(status);
                }
                sample = Instant::now();
            }
            if slot.now() >= deadline {
                if let Ok(transition) = supervisor.transition() {
                    let mut state = slot.state.lock().unwrap();
                    if state.status.idle_generation == idle.idle_generation {
                        *expiry = Some(transition);
                        let status = state.update("stopping", None);
                        drop(state);
                        slot.publish(status);
                        return child.finish(|| true).map_err(Into::into);
                    }
                }
            }
        }
    }
}

impl Child {
    fn check(&self) -> Result<()> {
        self.model.check().map_err(|_| ())?;
        if identity(&self.path)? != self.identity {
            return Err(());
        }
        match (&self.output).read(&mut [0]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            _ => Err(()),
        }
    }

    fn memory(&self) -> Option<u64> {
        use crate::services::performance::{phys_footprint, positive_pid};
        positive_pid(self.pid).and_then(phys_footprint)
    }

    fn record(
        &self,
        pending: &mut Pending,
        open: impl Fn() -> bool,
        slot: &Slot,
    ) -> WorkerResult<()> {
        let attempt = pending.active.as_ref().ok_or(WorkerError::Failed)?;
        if self.model.id != attempt.reservation.id() {
            return Err(WorkerError::Failed);
        }
        let sampled = std::cell::Cell::new(Instant::now());
        let live = || {
            if !open() || attempt.stopped.load(Ordering::Acquire) {
                return false;
            }
            if sampled.get().elapsed() >= Duration::from_secs(2) {
                sampled.set(Instant::now());
                let memory = self.memory();
                let mut state = slot.state.lock().unwrap();
                if state.status.state == "running" && state.status.footprint_bytes != memory {
                    let status = state.update("running", memory);
                    drop(state);
                    slot.publish(status);
                }
            }
            true
        };
        pending.finish = loop {
            if !live() {
                break None;
            }
            let req = match attempt.requests.recv_timeout(Duration::from_millis(25)) {
                Ok(Request::Run(req)) => req,
                Ok(Request::Finish(reply)) => break Some(reply),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break None,
            };
            let sending = req.usage.sending();
            if !(req.live)() || req.reply.is_closed() || !live() {
                continue;
            }
            pending.run = Some(req.reply);
            let pcm = pcm(&req.audio)?;
            let start = Instant::now();
            // Never send more audio after cancellation. Once the complete RUN
            // is on the pipe, briefly drain its reply so we can reset the session.
            let cancelled_at = std::cell::OnceCell::new();
            let receive = || {
                live()
                    || (open()
                        && cancelled_at.get_or_init(Instant::now).elapsed()
                            < Duration::from_secs(1))
            };
            let mut sent = None;
            let note = || sent = Some(sending.sent(req.model, req.purpose, pcm));
            let reply = self.exchange(2, pcm, start + DEADLINE, live, receive, note);
            if matches!(reply, Err(WorkerError::Cancelled)) {
                if let Some(sent) = sent.take() {
                    sent.canceled();
                }
            }
            let text = reply?;
            attempt.stages.lock().unwrap().run_ms += start.elapsed().as_secs_f64() * 1000.;
            self.check()?;
            if let Some(sent) = sent {
                sent.succeeded();
            }
            if let Some(reply) = pending.run.take().filter(|_| live() && (req.live)()) {
                let _ = reply.send(text);
            }
        };
        // Between RUNs we still own a synchronized stream. Even an abandoned
        // recording must destroy its session and acknowledge RESET before reuse.
        if pending.finish.is_some() && live() {
            self.exchange(3, &[], Instant::now() + DEADLINE, live, live, || {})?;
        } else {
            self.exchange(
                3,
                &[],
                Instant::now() + Duration::from_secs(1),
                &open,
                &open,
                || {},
            )?;
        }
        self.check()?;
        Ok(())
    }
}

fn pcm(bytes: &[u8]) -> Result<&[u8]> {
    crate::audio::wav::pcm16_mono_data(bytes)
        .filter(|data| (2..=1_952_000).contains(&data.len()))
        .ok_or(())
}

struct Child {
    path: PathBuf,
    identity: Identity,
    pid: libc::pid_t,
    input: Option<PipeWriter>,
    output: PipeReader,
    descriptor: String,
    model: VerifiedModel,
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.pid == 0 {
            return;
        }
        // SAFETY: this worker is the sole waiter and never releases the slot
        // or model until the child has been collected.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            while libc::waitpid(self.pid, std::ptr::null_mut(), 0) < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
        }
    }
}

impl Child {
    fn finish(mut self, live: impl Fn() -> bool) -> Result<()> {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(1);
        while live() && Instant::now() < deadline {
            let mut status = 0;
            // SAFETY: the worker exclusively owns this child. Clear the PID
            // immediately after collection so Drop cannot signal a reused PID.
            let pid = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if pid == self.pid {
                self.pid = 0;
                if status != 0 || !matches!(self.output.read(&mut [0]), Ok(0)) {
                    return Err(());
                }
                return self.model.check().map_err(|_| ());
            }
            if pid < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(());
            }
            thread::sleep(TICK);
        }
        Err(())
    }

    fn spawn(path: &Path, model: VerifiedModel) -> Result<Self> {
        let executable = path.to_path_buf();
        let stamp = identity(path)?;
        model.check().map_err(|_| ())?;
        let (pid, input, output, target) =
            helper_pipes::spawn(path, Some(model.file().as_raw_fd()))?;
        Ok(Self {
            path: executable,
            identity: stamp,
            pid,
            input: Some(input),
            output,
            model,
            descriptor: format!("/dev/fd/{target}"),
        })
    }

    /// `sent` runs once the whole request is on the pipe, before anything of the reply is read.
    fn exchange(
        &self,
        op: u16,
        payload: &[u8],
        deadline: Instant,
        send: impl Fn() -> bool,
        receive: impl Fn() -> bool,
        sent: impl FnOnce(),
    ) -> WorkerResult<String> {
        self.check()?;
        let step = |live: &dyn Fn() -> bool, action: &mut dyn FnMut() -> io::Result<usize>| loop {
            if !live() {
                return Err(WorkerError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(WorkerError::Failed);
            }
            match action() {
                Ok(0) => return Err(WorkerError::Failed),
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                Err(_) => return Err(WorkerError::Failed),
            }
        };
        let mut header = *b"EIPC\x02\0\0\0\0\0\0\0";
        header[6..8].copy_from_slice(&op.to_le_bytes());
        header[8..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        if !matches!((&self.output).read(&mut [0]),Err(e) if e.kind()==io::ErrorKind::WouldBlock) {
            return Err(WorkerError::Failed);
        }
        let mut input = self.input.as_ref().ok_or(())?;
        for mut chunk in [&header[..], payload] {
            while !chunk.is_empty() {
                let n = step(&send, &mut || input.write(chunk))?;
                chunk = &chunk[n..];
            }
        }
        sent();
        let read = |mut bytes: &mut [u8]| -> WorkerResult<()> {
            while !bytes.is_empty() {
                let n = step(&receive, &mut || (&self.output).read(bytes))?;
                bytes = &mut bytes[n..];
            }
            Ok(())
        };
        read(&mut header)?;
        if &header[..6] != b"EIPC\x02\0" {
            return Err(WorkerError::Failed);
        }
        let code = u16::from_le_bytes([header[6], header[7]]);
        let len = u32::from_le_bytes(header[8..].try_into().unwrap());
        let text = match (op, code, len) {
            (1, 0x8001, 0) | (3, 0x8004, 0) | (2, 0x8003, 0) => String::new(),
            (2, 0x8002, 1..=65536) => {
                let mut bytes = vec![0; len as usize];
                read(&mut bytes)?;
                let text = String::from_utf8(bytes).map_err(|_| ())?;
                if text.trim().is_empty() || text.contains('\0') {
                    return Err(WorkerError::Failed);
                }
                text
            }
            _ => return Err(WorkerError::Failed),
        };
        self.model.check().map_err(|_| ())?;
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::local_models::{LocalModels, ModelId};

    #[test]
    fn thread_creation_failure_clears_the_slot_before_start_returns() {
        let root = tempfile::tempdir().unwrap();
        let models = LocalModels::fixture(root.path().into(), None, root.path().join("unused"));
        let supervisor = &models.engine;
        supervisor.process.fail_spawn.store(true, Ordering::Release);
        let (send, events) = std::sync::mpsc::channel();
        supervisor.observe(move |status| send.send(status).unwrap());
        for id in [ModelId::Q8, ModelId::Q4] {
            let attempt = Engine::start(models.reserve(id));
            let loading = events.try_recv().unwrap();
            assert_eq!((loading.state, loading.model_id), ("loading", Some(id)));
            let failed = events.try_recv().unwrap();
            assert_eq!((failed.state, failed.model_id), ("failed", None));
            assert_eq!(supervisor.status().sequence, failed.sequence);
            assert!(tauri::async_runtime::block_on(attempt.finish()).is_err());
        }
    }

    #[test]
    fn blocked_writes_and_reads_time_out_and_reap() {
        for writing in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let program = temp.path().join("blocked");
            std::fs::write(&program, b"#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let manager = LocalModels::fixture(temp.path().into(), None, program.clone());
            let pin = manager.reserve(ModelId::Q4).verify(|| true).unwrap();
            let child = Child::spawn(&program, pin).unwrap();
            let pid = child.pid;
            let start = Instant::now();
            let payload = vec![0; if writing { 1_952_000 } else { 2 }];
            let mut sent = false;
            assert!(child
                .exchange(
                    2,
                    &payload,
                    start + Duration::from_millis(100),
                    || true,
                    || true,
                    || sent = true,
                )
                .is_err());
            // A request that was only partly written was never sent.
            assert_eq!(sent, !writing);
            drop(child);
            assert!(start.elapsed() >= Duration::from_millis(100));
            assert_eq!(
                // SAFETY: WNOHANG observes only this test child's PID.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }

    #[test]
    fn local_pcm_rejects_wrong_format_and_out_of_bounds_segments() {
        let mut valid = crate::audio::encode_wav(&[0.25; 320], 16000, 1);
        assert_eq!(pcm(&valid).unwrap().len(), 640);
        for index in [0, 4, 8, 16, 20, 22, 24, 28, 32, 34, 36, 40] {
            valid[index] ^= 1;
            assert!(pcm(&valid).is_err());
            valid[index] ^= 1;
        }
        assert!(pcm(&crate::audio::encode_wav(&[], 16000, 1)).is_err());
        assert!(pcm(&crate::audio::encode_wav(
            &vec![0.; 61 * 16000 + 1],
            16000,
            1
        ))
        .is_err());
    }
}
