//! A separate instance owns the execution copy from creation through reap.
//! Its only control channel is an inherited socket pair. EOF also covers SIGKILL.
use super::{
    files::{Identity, Result, Store},
    Cancellation,
};
use std::{
    ffi::OsStr,
    io::{Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const OWNER: &str = "--echo-polish-owner";
const START: &str = "start_failed";
const TICK: Duration = Duration::from_millis(20);
const STOP: Duration = Duration::from_secs(2);

// current_exe can retain the launch symlink, which may have changed or vanished.
fn executable_path(pid: libc::pid_t) -> Result<PathBuf> {
    let mut bytes = [0u8; 4096];
    // SAFETY: proc_pidpath writes at most bytes.len() bytes to this buffer.
    let len = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if len <= 0 || len as usize >= bytes.len() {
        return Err(START);
    }
    let path = PathBuf::from(OsStr::from_bytes(&bytes[..len as usize]));
    if !path.is_absolute() {
        return Err(START);
    }
    Ok(path)
}

pub(super) fn self_executable() -> Result<PathBuf> {
    executable_path(std::process::id() as libc::pid_t)
}

fn quiet(channel: &UnixStream, timeout: Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: channel.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is one live descriptor for the entire bounded poll.
    unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as i32) == 0 }
}

pub(super) struct Owner {
    process: Option<Child>,
    channel: UnixStream,
    #[cfg(test)]
    pub pid: u32,
}

impl Owner {
    pub fn start(
        store: &Store,
        expected: &Identity,
        cancel: &Cancellation,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<(Self, PathBuf)> {
        let (channel, peer) = UnixStream::pair().map_err(|_| START)?;
        channel.set_read_timeout(Some(STOP)).map_err(|_| START)?;
        channel.set_write_timeout(Some(STOP)).map_err(|_| START)?;
        let mut cmd = Command::new(self_executable()?);
        cmd.current_dir(&store.root)
            .env_clear()
            .process_group(0)
            .stdin(OwnedFd::from(peer))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(not(test))]
        cmd.arg(OWNER);
        #[cfg(test)]
        {
            cmd.args(["--exact", "services::polish::owner::owner_child"])
                .env("ECHO_TEST_OWNER", "1");
            if store.model.0 == "test.gguf" {
                cmd.env("ECHO_TEST_SYNTHETIC", "1");
            }
        }
        let mut owner = Self {
            process: Some(cmd.spawn().map_err(|_| START)?),
            channel,
            #[cfg(test)]
            pid: 0,
        };
        drop(cmd);
        let request = serde_json::to_vec(expected).map_err(|_| START)?;
        owner.channel.write_all(&request).map_err(|_| START)?;
        let until = Instant::now() + Duration::from_secs(45);
        while quiet(&owner.channel, TICK) {
            if cancel.cancelled() || Instant::now() >= until {
                return Err(START);
            }
        }
        let mut status = [0];
        owner.channel.read_exact(&mut status).map_err(|_| START)?;
        match status[0] {
            b'R' => admit()?,
            b'I' => return Err("invalid_files"),
            b'C' => return Err("installation_changed"),
            b'F' => return Err("io_failed"),
            _ => return Err(START),
        }
        owner.channel.write_all(b"G").map_err(|_| START)?;
        let mut leaf = [0; 16];
        owner.channel.read_exact(&mut leaf).map_err(|_| START)?;
        #[cfg(test)]
        {
            let mut pid = [0; 4];
            owner.channel.read_exact(&mut pid).map_err(|_| START)?;
            owner.pid = u32::from_be_bytes(pid);
        }
        let socket = store
            .scratch
            .join(uuid::Uuid::from_bytes(leaf).to_string())
            .join("echo.sock");
        Ok((owner, socket))
    }

    pub fn running(&mut self) -> bool {
        matches!(self.process.as_mut().unwrap().try_wait(), Ok(None))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.channel.shutdown(std::net::Shutdown::Both);
        let until = Instant::now() + STOP;
        while self.running() {
            if Instant::now() >= until {
                // If the OS delays cleanup, still collect the owner without
                // blocking Echo or killing the only process that can reap the runner.
                let mut process = self.process.take().unwrap();
                std::thread::spawn(move || process.wait());
                break;
            }
            std::thread::sleep(TICK);
        }
    }
}

pub(crate) fn run_if_owner() -> bool {
    if !std::env::args_os().skip(1).eq([OWNER]) {
        return false;
    }
    let _ = serve();
    true
}

#[test]
fn owner_child() {
    if std::env::var_os("ECHO_TEST_OWNER").is_some() {
        serve().unwrap();
    }
}

fn serve() -> Result<()> {
    // Accept only our own direct child bootstrap, never a path or command line
    // from another process. The parent puts the app-data root in the cwd.
    // SAFETY: getppid takes no arguments.
    let parent = executable_path(unsafe { libc::getppid() })?;
    if parent.as_os_str() != self_executable()?.as_os_str() {
        return Err(START);
    }
    let channel = UnixStream::from(
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| START)?,
    );
    if !channel.peer_addr().is_ok_and(|addr| addr.is_unnamed()) {
        return Err(START);
    }
    channel.set_read_timeout(Some(STOP)).map_err(|_| START)?;
    channel.set_write_timeout(Some(STOP)).map_err(|_| START)?;
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: This process has already exec'd. Its child inherits the zero limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } != 0 {
        return Err(START);
    }
    let root = std::env::current_dir().map_err(|_| START)?;
    let store = Store::new(root);
    #[cfg(test)]
    let store = {
        let mut store = store;
        store.scratch = store.root.join("run");
        if std::env::var_os("ECHO_TEST_SYNTHETIC").is_some() {
            store.synthetic();
        }
        store
    };
    use serde::Deserialize;
    let proof = Identity::deserialize(&mut serde_json::Deserializer::from_reader(
        (&channel).take(8192),
    ))
    .map_err(|_| START)?;
    supervise(&store, proof, channel)
}

fn supervise(store: &Store, proof: Identity, mut channel: UnixStream) -> Result<()> {
    let scratch = match store.execution(&proof, &|| quiet(&channel, Duration::ZERO)) {
        Ok(stage) => stage,
        Err(error) => {
            let _ = channel.write_all(match error {
                "invalid_files" => b"I",
                "installation_changed" => b"C",
                _ => b"F",
            });
            return Err(error);
        }
    };
    let cwd = store.scratch.join(&scratch.leaf);
    let socket = cwd.join("echo.sock");
    let leaf = uuid::Uuid::parse_str(&scratch.leaf).map_err(|_| START)?;
    channel.write_all(b"R").map_err(|_| START)?;
    let mut go = [0];
    channel.read_exact(&mut go).map_err(|_| START)?;
    if go != *b"G"
        || !scratch.bound()
        || socket.as_os_str().len() >= 104
        || !quiet(&channel, Duration::ZERO)
    {
        return Err(START);
    }
    let mut child = runner(&cwd, store.model.0, &socket)?
        .current_dir(&cwd)
        .env("HOME", &cwd)
        .env("TMPDIR", &cwd)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| START)?;
    let sent = channel.write_all(leaf.as_bytes());
    #[cfg(test)]
    let sent = sent.and_then(|_| channel.write_all(&child.id().to_be_bytes()));
    while sent.is_ok() && quiet(&channel, TICK) && matches!(child.try_wait(), Ok(None)) {}
    let _ = child.kill();
    let _ = child.wait();
    scratch.clean_socket();
    Ok(())
}

fn runner(cwd: &Path, model: &str, socket: &Path) -> Result<Command> {
    #[cfg(test)]
    if model == "test.gguf" {
        let mut cmd = Command::new(self_executable()?);
        cmd.env_clear().env("ECHO_TEST_RUNNER", "1").args([
            "--exact",
            "services::polish::manager::tests::synthetic_runner",
        ]);
        return Ok(cmd);
    }
    let mut cmd = Command::new(cwd.join("llama-server"));
    cmd.env_clear();
    cmd.arg("-m")
        .arg(cwd.join(model))
        .args(["--offline", "--host"])
        .arg(socket)
        .args([
            "--no-ui",
            "--no-slots",
            "--parallel",
            "1",
            "--ctx-size",
            "2048",
            "--cache-ram",
            "0",
            "--no-context-shift",
            "--no-warmup",
            "--jinja",
            "--reasoning",
            "auto",
            "--reasoning-format",
            "deepseek",
        ]);
    Ok(cmd)
}
