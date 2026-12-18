//! EASP v1. Every request owns a fresh sibling and accepts a single terminal
//! frame only with EOF, the matching exit code and an unchanged executable.
use super::{AppleSpeech, Approval, Catalog, EchoStorage, Result, Supervisor};
use crate::services::helper_pipes::{self, identity, Identity};
use std::{
    io::{self, PipeReader, PipeWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Condvar, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const PROBE: Duration = Duration::from_secs(15);
const INSTALL: Duration = Duration::from_secs(15 * 60);
const CANCEL: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(5);
const FAILED: &str = "failed";
const UNAVAILABLE: &str = "unavailable";
const PREFIX: &[u8] = b"EASP\x01\0";

fn supported(version: &str) -> bool {
    let mut numbers = version.split('.');
    numbers
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|v| v >= 26)
        && numbers.all(|part| part.parse::<u32>().is_ok())
}

pub(super) fn platform_supported() -> bool {
    let mut buffer = [0u8; 64];
    let mut len = buffer.len();
    // SAFETY: the kernel writes at most len bytes into buffer. No new value is supplied.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    result == 0
        && buffer
            .get(..len)
            .and_then(|s| s.strip_suffix(&[0]))
            .and_then(|s| std::str::from_utf8(s).ok())
            .is_some_and(supported)
}

fn sibling(host: &Path) -> Result<PathBuf> {
    if !host.is_absolute() || !host.parent().is_some_and(|p| p.ends_with("Contents/MacOS")) {
        return Err(UNAVAILABLE);
    }
    Ok(host.with_file_name("echo-apple-speech"))
}

#[derive(Default)]
pub(super) struct Helper {
    pinned: OnceLock<Identity>,
    closed: AtomicBool,
    running: Mutex<bool>,
    reaped: Condvar,
    #[cfg(test)]
    pub(super) fixture: Option<(PathBuf, bool)>,
}

impl Helper {
    fn path(&self) -> Result<PathBuf> {
        #[cfg(test)]
        if let Some((path, supported)) = &self.fixture {
            return supported.then(|| path.clone()).ok_or("unsupported");
        }
        if !platform_supported() {
            return Err("unsupported");
        }
        sibling(&std::env::current_exe().map_err(|_| UNAVAILABLE)?)
    }

    fn check(&self, path: &Path) -> Result<()> {
        let stamp = identity(path).map_err(|_| UNAVAILABLE)?;
        if path.canonicalize().map_err(|_| UNAVAILABLE)? != path
            || *self.pinned.get_or_init(|| stamp) != stamp
        {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }

    fn start(&self, timeout: Duration) -> Result<Child<'_>> {
        let deadline = Instant::now() + timeout;
        let path = self.path()?;
        self.check(&path)?;
        let mut running = self.running.lock().unwrap();
        if *running || self.closed.load(Ordering::Acquire) {
            return Err(UNAVAILABLE);
        }
        let (pid, input, output, _) = helper_pipes::spawn(&path, None).map_err(|_| UNAVAILABLE)?;
        *running = true;
        drop(running);
        let child = Child {
            owner: self,
            path,
            pid,
            input,
            output,
            deadline,
        };
        child.check()?;
        Ok(child)
    }

    pub(super) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let running = self.running.lock().unwrap();
        drop(self.reaped.wait_while(running, |running| *running).unwrap());
    }
}

struct Child<'a> {
    owner: &'a Helper,
    path: PathBuf,
    pid: libc::pid_t,
    input: PipeWriter,
    output: PipeReader,
    deadline: Instant,
}

impl Drop for Child<'_> {
    fn drop(&mut self) {
        if self.pid != 0 {
            // SAFETY: only this child owner waits. Successful collection clears pid.
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                while libc::waitpid(self.pid, std::ptr::null_mut(), 0) < 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {
                }
            }
        }
        *self.owner.running.lock().unwrap() = false;
        self.owner.reaped.notify_all();
    }
}

fn frame(op: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + payload.len());
    bytes.extend_from_slice(PREFIX);
    bytes.extend_from_slice(&op.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

impl Child<'_> {
    fn live(&self) -> Result<()> {
        if self.owner.closed.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            return Err(FAILED);
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        self.owner.check(&self.path)?;
        self.live()?;
        match (&self.output).read(&mut [0]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            _ => Err(FAILED),
        }
    }

    fn send(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            self.live()?;
            match self.input.write(bytes) {
                Ok(0) => return Err(FAILED),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                Err(_) => return Err(FAILED),
            }
        }
        Ok(())
    }

    fn receive(
        &mut self,
        mut control: impl FnMut(&mut Self) -> Result<()>,
    ) -> Result<(u16, Vec<u8>)> {
        let mut read = |mut bytes: &mut [u8]| -> Result<()> {
            while !bytes.is_empty() {
                self.live()?;
                control(self)?;
                match self.output.read(bytes) {
                    Ok(0) => return Err(FAILED),
                    Ok(n) => bytes = &mut bytes[n..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                    Err(_) => return Err(FAILED),
                }
            }
            Ok(())
        };
        let mut header = [0; 12];
        read(&mut header)?;
        let code = u16::from_le_bytes([header[6], header[7]]);
        let len = u32::from_le_bytes(header[8..].try_into().unwrap());
        if &header[..6] != PREFIX || len > 65_536 {
            return Err(FAILED);
        }
        let mut bytes = vec![0; len as usize];
        read(&mut bytes)?;
        Ok((code, bytes))
    }

    fn finish(mut self, expected: i32) -> Result<()> {
        self.deadline = self.deadline.min(Instant::now() + Duration::from_secs(1));
        loop {
            self.live()?;
            let mut status = 0;
            // SAFETY: this worker owns pid until this call collects it.
            let result = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if result == self.pid {
                self.pid = 0;
                if !libc::WIFEXITED(status)
                    || libc::WEXITSTATUS(status) != expected
                    || !matches!(self.output.read(&mut [0]), Ok(0))
                {
                    return Err(FAILED);
                }
                return self.owner.check(&self.path);
            }
            if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(FAILED);
            }
            thread::sleep(TICK);
        }
    }
}

fn asset(bytes: &[u8]) -> Result<&'static str> {
    match bytes {
        b"supported" => Ok("supported"),
        b"installed" => Ok("installed"),
        b"unsupported" => Ok("unsupported"),
        b"downloading" => Ok("downloading"),
        _ => Err(FAILED),
    }
}

fn parse(bytes: &[u8]) -> Result<Catalog> {
    let mut catalog = Catalog::new();
    let rows = std::str::from_utf8(bytes).map_err(|_| FAILED)?;
    for line in rows.split_inclusive('\n') {
        let (tag, state) = line
            .strip_suffix('\n')
            .and_then(|row| row.split_once('\t'))
            .ok_or(FAILED)?;
        if !(1..=128).contains(&tag.len())
            || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || catalog
                .last_key_value()
                .is_some_and(|(last, _)| last.as_str() >= tag)
        {
            return Err(FAILED);
        }
        catalog.insert(tag.to_owned(), asset(state.as_bytes())?);
    }
    Ok(catalog)
}

impl AppleSpeech {
    pub(super) fn catalog(&self, owner: Option<u64>) -> Result<Catalog> {
        let mut child = self.helper.start(PROBE)?;
        child.send(&frame(4, &[]))?;
        let (code, bytes) = child.receive(|_| {
            if owner.is_some_and(|epoch| self.state.lock().unwrap().owner != epoch) {
                return Err(FAILED);
            }
            Ok(())
        })?;
        if code == 0x8104 && bytes.is_empty() {
            child.finish(1)?;
            return Err(UNAVAILABLE);
        }
        if code != 0x8005 {
            return Err(FAILED);
        }
        let catalog = parse(&bytes)?;
        child.finish(0)?;
        Ok(catalog)
    }

    fn cancelled(&self, id: &str) -> bool {
        !self
            .state
            .lock()
            .unwrap()
            .active(id)
            .is_ok_and(|op| op.phase == "installing")
    }

    pub(super) fn attempt(
        &self,
        id: &str,
        approval: &Approval,
        storage: &EchoStorage,
        engine: &Supervisor,
    ) -> Result<&'static str> {
        if self.cancelled(id) {
            return Ok("cancelled");
        }
        let tag = approval.locale.as_bytes();
        let mut probe = self.helper.start(PROBE)?;
        probe.send(&frame(5, tag))?;
        let (code, bytes) = match probe.receive(|_| {
            if self.cancelled(id) {
                Err(FAILED)
            } else {
                Ok(())
            }
        }) {
            Err(_) if self.cancelled(id) => return Ok("cancelled"),
            result => result?,
        };
        if code != 0x8006 || asset(&bytes)? != "supported" {
            return Ok("refused");
        }
        probe.finish(0)?;
        let mut child = self.helper.start(INSTALL)?;
        let request = frame(6, tag);
        // Wait for storage before taking admission. Keep both through the single
        // nonblocking write (<= 140 bytes, below PIPE_BUF).
        let dispatched = storage
            .with_settings_revision(approval.revision, || -> Result<bool> {
                let _admission = engine.transition().map_err(|_| "refused")?;
                child.check()?;
                let mut state = self.state.lock().unwrap();
                if state.active(id)?.phase != "installing" {
                    return Ok(false);
                }
                child.live()?;
                if child.input.write(&request).ok() != Some(request.len()) {
                    return Err(FAILED);
                }
                Ok(true)
            })
            .map_err(|_| "refused")??;
        if !dispatched {
            return Ok("cancelled");
        }
        let mut sent = false;
        let (code, bytes) = child.receive(|child| {
            if !sent && self.cancelled(id) {
                sent = true;
                child.deadline = child.deadline.min(Instant::now() + CANCEL);
                // Completion may already have closed stdin. Still drain its reply.
                let _ = child.send(&frame(7, &[]));
            }
            Ok(())
        })?;
        let outcome = match code {
            0x8007 if bytes == b"installed" => "installed",
            0x8106..=0x8108 if bytes.is_empty() || asset(&bytes).is_ok() => match code {
                0x8108 => "full",
                0x8107 if sent => "cancelled",
                _ => "failed",
            },
            _ => return Err(FAILED),
        };
        child.finish(i32::from(code != 0x8007))?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_version_and_only_the_fixed_sibling() {
        for version in ["", "13.3", "15.6.1", "25.9", "26.x", "26."] {
            assert!(!supported(version));
        }
        assert!(supported("26.0") && supported("27.1.2"));
        for host in [
            "Contents/MacOS/echo",
            "/tmp/echo",
            "/tmp/Contents/MacOSx/echo",
        ] {
            assert!(sibling(Path::new(host)).is_err());
        }
        assert_eq!(
            sibling(Path::new("/Echo.app/Contents/MacOS/echo")).unwrap(),
            Path::new("/Echo.app/Contents/MacOS/echo-apple-speech")
        );
    }

    #[test]
    fn blocked_writes_and_reads_have_a_deadline_and_reap() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("blocked");
        std::fs::write(&path, b"#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let service = AppleSpeech::fixture(path, true);
        for writing in [true, false] {
            let start = Instant::now();
            let mut child = service.helper.start(Duration::from_millis(150)).unwrap();
            let pid = child.pid;
            if writing {
                assert!(child.send(&vec![0; 1_952_000]).is_err());
            } else {
                assert!(child.receive(|_| Ok(())).is_err());
            }
            drop(child);
            assert!((Duration::from_millis(150)..Duration::from_secs(3)).contains(&start.elapsed()));
            super::super::tests::reaped(pid);
        }
    }
}
