use super::{AtomicBool, Engine, Ordering, Request};
use crate::services::local_models::VerifiedModel;
use std::{
    ffi::CString,
    fs::File,
    io::{self, PipeReader, PipeWriter, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        mpsc::{Receiver, RecvTimeoutError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

static RESIDENT: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
static REAPED: Condvar = Condvar::new();

pub(crate) fn shutdown() {
    let Ok(slot) = RESIDENT.lock() else {
        return;
    };
    if let Some(stop) = slot.as_ref() {
        stop.store(true, Ordering::Release);
    }
    let _result = REAPED.wait_timeout_while(slot, Duration::from_secs(3), |slot| slot.is_some());
}
const TICK: Duration = Duration::from_millis(5);
const DEADLINE: Duration = Duration::from_secs(45);
type Result<T> = std::result::Result<T, ()>;

pub(super) fn executable() -> Result<PathBuf> {
    let host = std::env::current_exe().map_err(|_| ())?;
    if !host.is_absolute() || !host.parent().is_some_and(|p| p.ends_with("Contents/MacOS")) {
        return Err(());
    }
    let path = host.with_file_name("echo-local-engine");
    let m = path.symlink_metadata().map_err(|_| ())?;
    if !m.is_file()
        || m.permissions().mode() & 0o111 == 0
        || path.canonicalize().map_err(|_| ())? != path
    {
        return Err(());
    }
    Ok(path)
}

struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut slot) = RESIDENT.lock() {
            *slot = None;
            REAPED.notify_all();
        }
    }
}

pub(super) fn start(engine: &Engine, rx: Receiver<Request>) {
    {
        let Ok(mut slot) = RESIDENT.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        *slot = Some(engine.stopped.clone());
    }
    let slot = Slot;
    let reservation = engine.reservation.clone();
    let stopped = engine.stopped.clone();
    let stages = engine.stages.clone();
    #[cfg(test)]
    let fixture = reservation.helper();
    let _ = thread::Builder::new()
        .name("echo-local".into())
        .spawn(move || -> Result<()> {
            let _slot = slot;
            let live = || !stopped.load(Ordering::Acquire);
            #[cfg(test)]
            let path = fixture.map_or_else(executable, Ok)?;
            #[cfg(not(test))]
            let path = executable()?;
            let model = reservation.verify(live).map_err(|_| ())?;
            if !live() {
                return Err(());
            }
            let child = Child::spawn(&path, model)?;
            let start = Instant::now();
            child.exchange(1, child.descriptor.as_bytes(), start + DEADLINE, live)?;
            stages.lock().map_err(|_| ())?.load_ms = start.elapsed().as_secs_f64() * 1000.;
            while live() {
                let req = match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(req) => req,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let req = match req {
                    Request::Run(req) => req,
                    Request::Finish(reply) => {
                        child.finish(live)?;
                        drop(_slot);
                        let _ = reply.send(());
                        return Ok(());
                    }
                };
                if !(req.live)() || req.reply.is_closed() {
                    continue;
                }
                let pcm = pcm(&req.audio)?;
                let start = Instant::now();
                let text = child.exchange(2, pcm, start + DEADLINE, live)?;
                stages.lock().map_err(|_| ())?.run_ms += start.elapsed().as_secs_f64() * 1000.;
                child.model.check().map_err(|_| ())?;
                if live() && (req.live)() {
                    let _ = req.reply.send(text);
                }
            }
            Ok(())
        });
}

fn pcm(bytes: &[u8]) -> Result<&[u8]> {
    crate::audio::wav::pcm16_mono_data(bytes)
        .filter(|data| (2..=1_952_000).contains(&data.len()))
        .ok_or(())
}

struct Child {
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
        let deadline = Instant::now() + Duration::from_secs(3);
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
        let (reader, input) = io::pipe().map_err(|_| ())?;
        let (output, writer) = io::pipe().map_err(|_| ())?;
        let null = File::options()
            .write(true)
            .open("/dev/null")
            .map_err(|_| ())?;
        let target = null.as_raw_fd();
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| ())?;
        let mut pid = 0;
        let descriptors = [
            (reader.as_raw_fd(), 0),
            (writer.as_raw_fd(), 1),
            (target, 2),
            (model.file().as_raw_fd(), target),
        ];
        if descriptors.iter().any(|(fd, _)| *fd < 3) {
            return Err(());
        }
        model.check().map_err(|_| ())?;
        // SAFETY: descriptor owners, path and terminated pointer arrays live
        // through spawn. Darwin CLOEXEC_DEFAULT excludes unrelated parent FDs.
        unsafe {
            for fd in [input.as_raw_fd(), output.as_raw_fd()] {
                if libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) < 0 {
                    return Err(());
                }
            }
            let mut attrs = std::ptr::null_mut();
            let mut actions = std::ptr::null_mut();
            if libc::posix_spawnattr_init(&mut attrs) != 0 {
                return Err(());
            }
            if libc::posix_spawn_file_actions_init(&mut actions) != 0 {
                libc::posix_spawnattr_destroy(&mut attrs);
                return Err(());
            }
            let null = std::ptr::null_mut();
            let argv = [path.as_ptr().cast_mut(), null];
            let ok = libc::posix_spawnattr_setflags(
                &mut attrs,
                libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16,
            ) == 0
                && descriptors.into_iter().all(|(fd, to)| {
                    libc::posix_spawn_file_actions_adddup2(&mut actions, fd, to) == 0
                })
                && libc::posix_spawn(
                    &mut pid,
                    path.as_ptr(),
                    &actions,
                    &attrs,
                    argv.as_ptr(),
                    [null].as_ptr(),
                ) == 0;
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attrs);
            if !ok {
                return Err(());
            }
        }
        Ok(Self {
            pid,
            input: Some(input),
            output,
            model,
            descriptor: format!("/dev/fd/{target}"),
        })
    }

    fn exchange(
        &self,
        op: u16,
        payload: &[u8],
        deadline: Instant,
        live: impl Fn() -> bool,
    ) -> Result<String> {
        self.model.check().map_err(|_| ())?;
        let step = |action: &mut dyn FnMut() -> io::Result<usize>| loop {
            if !live() || Instant::now() >= deadline {
                return Err(());
            }
            match action() {
                Ok(0) => return Err(()),
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                Err(_) => return Err(()),
            }
        };
        let mut header = *b"EIPC\x01\0\0\0\0\0\0\0";
        header[6..8].copy_from_slice(&op.to_le_bytes());
        header[8..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        if !matches!((&self.output).read(&mut [0]),Err(e) if e.kind()==io::ErrorKind::WouldBlock) {
            return Err(());
        }
        let mut input = self.input.as_ref().ok_or(())?;
        for mut chunk in [&header[..], payload] {
            while !chunk.is_empty() {
                let n = step(&mut || input.write(chunk))?;
                chunk = &chunk[n..];
            }
        }
        let read = |mut bytes: &mut [u8]| -> Result<()> {
            while !bytes.is_empty() {
                let n = step(&mut || (&self.output).read(bytes))?;
                bytes = &mut bytes[n..];
            }
            Ok(())
        };
        read(&mut header)?;
        if &header[..6] != b"EIPC\x01\0" {
            return Err(());
        }
        let code = u16::from_le_bytes([header[6], header[7]]);
        let len = u32::from_le_bytes(header[8..].try_into().unwrap());
        let text = match (op, code, len) {
            (1, 0x8001, 0) | (2, 0x8003, 0) => String::new(),
            (2, 0x8002, 1..=65536) => {
                let mut bytes = vec![0; len as usize];
                read(&mut bytes)?;
                let text = String::from_utf8(bytes).map_err(|_| ())?;
                if text.trim().is_empty() || text.contains('\0') {
                    return Err(());
                }
                text
            }
            _ => return Err(()),
        };
        self.model.check().map_err(|_| ())?;
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::local_models::LocalModels;

    #[test]
    fn blocked_writes_and_reads_time_out_and_reap() {
        for writing in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let program = temp.path().join("blocked");
            std::fs::write(&program, b"#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let manager = LocalModels::fixture(temp.path().into(), None, program.clone());
            let pin = manager.reserve().verify(|| true).unwrap();
            let child = Child::spawn(&program, pin).unwrap();
            let pid = child.pid;
            let start = Instant::now();
            let payload = vec![0; if writing { 1_952_000 } else { 2 }];
            assert!(child
                .exchange(2, &payload, start + Duration::from_millis(100), || true)
                .is_err());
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
