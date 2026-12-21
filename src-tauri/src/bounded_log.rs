mod files;
mod records;

pub(crate) use files::Location;
use files::{identity, Directory, Identity};
#[cfg(test)]
use std::fs;
use std::io::{self, BufReader, Read, Write};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, Once,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RETENTION: u64 = 14 * 24 * 60 * 60 * 1000;
const TEMP_PREFIX: &str = ".echo-log-normalize-";
const ACTIVE_NAME: &str = "Echo.log";
const ARCHIVE_NAMES: [&str; 2] = ["Echo.1.log", "Echo.2.log"];
const MAX_FILE_BYTES: u64 = 1_048_576;
const MAX_WRITE_BYTES: usize = 65_536;
const TRUNCATED_SUFFIX: &[u8] = b" [record-truncated]\n";

const NAMES: [&str; 3] = [ACTIVE_NAME, ARCHIVE_NAMES[0], ARCHIVE_NAMES[1]];

#[cfg(test)]
pub fn dispatch(log_directory: PathBuf) -> Result<fern::Dispatch, String> {
    BoundedLogWriter::open(log_directory, MAX_FILE_BYTES)
        .map(BoundedLogWriter::dispatch)
        .map_err(|_| "diagnostic_log_open_failed".to_owned())
}

pub fn deferred(directory: PathBuf) -> (fern::Dispatch, Control) {
    let (writer, control) = BoundedLogWriter::deferred(directory, MAX_FILE_BYTES, Box::new(now_ms));
    (writer.dispatch(), control)
}

pub fn platform_log_directory(identifier: &str) -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    let directory = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Library/Logs").join(identifier));

    #[cfg(target_os = "windows")]
    let directory = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join(identifier).join("logs"));

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let directory = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".local/share"))
        })
        .map(|base| base.join(identifier).join("logs"));

    directory.ok_or_else(|| "diagnostic_log_directory_unavailable".to_string())
}

fn now_ms() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(io::Error::other)
}

fn temporary(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX).is_some_and(|suffix| {
        uuid::Uuid::parse_str(suffix)
            .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == suffix)
    })
}

fn archives(directory: &Directory) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in directory.entries()? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if records::legacy(&name) || temporary(&name) {
            directory.id(&name)?;
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn probe(path: &Location, prefix: &str) -> io::Result<()> {
    let directory = path.open(true)?;
    for name in NAMES {
        directory.id(name)?;
    }
    archives(&directory)?;
    directory.existing(ACTIVE_NAME, true)?;
    directory.probe(prefix)
}

pub fn exists(path: &Location) -> bool {
    path.open(false)
        .and_then(|directory| directory.id(ACTIVE_NAME))
        .is_ok_and(|id| id.is_some())
}

type Clock = Box<dyn Fn() -> io::Result<u64> + Send + Sync>;

struct Store {
    directory: Arc<Location>,
    limit: usize,
    active: Option<(Identity, u64)>,
    earliest: Option<u64>,
    last: u64,
}

impl Store {
    fn expiry_due(&self, now: u64) -> bool {
        self.earliest
            .is_some_and(|stamp| now.saturating_sub(stamp) >= RETENTION)
    }

    fn due(&self, now: u64) -> bool {
        self.active.is_none() || now < self.last || self.expiry_due(now)
    }

    fn sweep(&mut self, dir: &Directory, now: u64) -> io::Result<()> {
        let mut preserve_layout =
            self.active.take().is_some() && now >= self.last && self.expiry_due(now);
        let mut legacy = records::Records::default();
        let mut old = Vec::new();
        for name in archives(dir)? {
            if let Some(file) = dir.existing(&name, false)? {
                let id = identity(&file)?;
                if !temporary(&name) {
                    legacy.read(BufReader::new(file), 0, now, self.limit)?;
                }
                old.push((name, id));
            }
        }
        let mut records = records::Records::default();
        let mut ids = [None; 3];
        let mut original = [Vec::new(), Vec::new(), Vec::new()];
        for (i, name) in NAMES.iter().enumerate().rev() {
            if let Some(file) = dir.existing(name, false)? {
                ids[i] = Some(identity(&file)?);
                let mut reader = BufReader::new(file);
                reader
                    .by_ref()
                    .take(self.limit as u64 + 1)
                    .read_to_end(&mut original[i])?;
                if original[i].len() > self.limit {
                    preserve_layout = false;
                    records.read(original[i].as_slice().chain(reader), i, now, self.limit)?;
                } else {
                    records.read(original[i].as_slice(), i, now, self.limit)?;
                }
            }
        }
        if records.merge_legacy(legacy) {
            preserve_layout = false;
        }
        let cutoff = preserve_layout.then(|| now - RETENTION);
        let (files, earliest) = records.pack(self.limit, cutoff);
        let mut active = None;
        for (i, name) in NAMES.iter().enumerate() {
            if i > 0 && files[i].is_empty() {
                if let Some(id) = ids[i] {
                    dir.remove(name, id)?;
                }
            } else {
                let id = match ids[i] {
                    Some(id) if original[i] == files[i] => {
                        dir.keep_private(name, id)?;
                        id
                    }
                    previous => dir.replace(name, previous, &files[i])?,
                };
                if i == 0 {
                    active = Some((id, files[i].len() as u64));
                }
            }
        }
        for (name, id) in old {
            // A read-only archive or abandoned scratch file cannot invalidate
            // an already committed rotation. Retry at the next sweep.
            if let Err(error) = dir.remove(&name, id) {
                if dir.id(&name)? != Some(id) {
                    return Err(error);
                }
            }
        }
        self.active = active;
        self.earliest = earliest;
        self.last = now;
        Ok(())
    }

    fn maintain(&mut self, now: u64) -> io::Result<Duration> {
        if self.due(now) {
            self.sweep(&self.directory.open(true)?, now)?;
        }
        self.last = now;
        // Recheck wall time after sleep, forward jumps or rollback even when idle.
        Ok(Duration::from_millis(
            self.earliest
                .map_or(60_000, |stamp| (RETENTION - (now - stamp)).min(60_000)),
        ))
    }

    fn append(&mut self, now: u64, line: &[u8]) -> io::Result<()> {
        let dir = self.directory.open(true)?;
        let mut active = dir.existing(ACTIVE_NAME, true)?;
        let observed = active
            .as_ref()
            .map(|file| -> io::Result<_> { Ok((identity(file)?, file.metadata()?.len())) })
            .transpose()?;
        if self.due(now) || observed != self.active {
            drop(active);
            self.sweep(&dir, now)?;
            active = dir.existing(ACTIVE_NAME, true)?;
        }
        let (id, size) = self
            .active
            .take()
            .ok_or_else(|| io::Error::other("missing log"))?;
        let mut file = active.ok_or_else(|| io::Error::other("missing log"))?;
        if identity(&file)? != id || file.metadata()?.len() != size {
            return Err(io::Error::other("changed log"));
        }
        if size + line.len() as u64 > self.limit as u64 {
            drop(file);
            let previous = dir.id(ARCHIVE_NAMES[0])?;
            let oldest = dir.id(ARCHIVE_NAMES[1])?;
            if let Some(id) = oldest {
                dir.remove(ARCHIVE_NAMES[1], id)?;
            }
            if let Some(id) = previous {
                dir.rotate(ARCHIVE_NAMES[0], ARCHIVE_NAMES[1], id)?;
            }
            dir.rotate(ACTIVE_NAME, ARCHIVE_NAMES[0], id)?;
            let next = dir.replace(ACTIVE_NAME, None, line)?;
            self.active = Some((next, line.len() as u64));
        } else {
            file.write_all(line)?;
            self.active = Some((id, size + line.len() as u64));
        }
        self.earliest.get_or_insert(now);
        self.last = now;
        Ok(())
    }
}

struct Shared {
    directory: Arc<Location>,
    store: Mutex<Store>,
    clock: Clock,
    started: Once,
    stopped: AtomicBool,
    notify: mpsc::SyncSender<()>,
    receiver: Mutex<Option<mpsc::Receiver<()>>>,
}

#[derive(Clone)]
pub struct Control(Arc<Shared>);

impl Control {
    pub fn directory(&self) -> &Location {
        &self.0.directory
    }

    pub fn start(&self) {
        self.ensure_started();
        // Report only after releasing the writer lock. An unavailable sink
        // must not recursively log its own write failures.
        let ready = self
            .0
            .store
            .lock()
            .is_ok_and(|store| store.active.is_some());
        if !ready {
            log::warn!(
                "Could not harden diagnostic log permissions: diagnostic_log_directory_unwritable"
            );
        }
    }

    fn ensure_started(&self) {
        self.0.started.call_once(|| {
            let delay = self.delay();
            let Ok(mut receiver) = self.0.receiver.lock() else {
                return;
            };
            let Some(receiver) = receiver.take() else {
                return;
            };
            let thread = self.clone();
            let _ = std::thread::Builder::new()
                .name("echo-log-retention".into())
                .spawn(move || {
                    let mut delay = delay;
                    while !thread.stopped() {
                        let _ = receiver.recv_timeout(delay);
                        if thread.stopped() {
                            break;
                        }
                        delay = thread.delay();
                    }
                });
        });
    }

    fn delay(&self) -> Duration {
        let Ok(mut store) = self.0.store.lock() else {
            return Duration::from_secs(60);
        };
        (self.0.clock)()
            .and_then(|now| store.maintain(now))
            .unwrap_or(Duration::from_secs(60))
    }

    fn wake(&self) {
        let _ = self.0.notify.try_send(());
    }
    fn stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
        self.wake();
    }
}

struct BoundedLogWriter {
    control: Control,
    pending: Vec<u8>,
    truncated: bool,
}

impl BoundedLogWriter {
    fn deferred(directory: PathBuf, max_size: u64, clock: Clock) -> (Self, Control) {
        let (notify, receiver) = mpsc::sync_channel(1);
        let directory = Arc::new(Location::new(directory));
        let control = Control(Arc::new(Shared {
            directory: directory.clone(),
            store: Mutex::new(Store {
                directory,
                limit: max_size as usize,
                active: None,
                earliest: None,
                last: 0,
            }),
            clock,
            started: Once::new(),
            stopped: AtomicBool::new(false),
            notify,
            receiver: Mutex::new(Some(receiver)),
        }));
        (
            Self {
                control: control.clone(),
                pending: Vec::new(),
                truncated: false,
            },
            control,
        )
    }

    #[cfg(test)]
    fn open(directory: PathBuf, max_size: u64) -> io::Result<Self> {
        let (writer, control) = Self::deferred(directory, max_size, Box::new(now_ms));
        control.0.store.lock().unwrap().maintain(now_ms()?)?;
        control.start();
        Ok(writer)
    }

    fn dispatch(self) -> fern::Dispatch {
        fern::Dispatch::new().chain(Box::new(self) as Box<dyn Write + Send>)
    }

    fn commit(&mut self) -> io::Result<()> {
        let bytes = std::mem::take(&mut self.pending);
        let truncated = std::mem::take(&mut self.truncated);
        self.control.ensure_started();
        let shared = &self.control.0;
        let mut store = shared
            .store
            .lock()
            .map_err(|_| io::Error::other("log unavailable"))?;
        let now = (shared.clock)()?;
        let mut line = format!("[{now}] ").into_bytes();
        let limit = store.limit.min(MAX_WRITE_BYTES);
        let suffix = if truncated || line.len() + bytes.len() + 1 > limit {
            TRUNCATED_SUFFIX
        } else {
            b"\n"
        };
        let mut keep = bytes
            .len()
            .min(limit.saturating_sub(line.len() + suffix.len()));
        while keep > 0 && bytes.get(keep).is_some_and(|byte| byte & 0xc0 == 0x80) {
            keep -= 1;
        }
        line.extend_from_slice(&bytes[..keep]);
        line.extend_from_slice(suffix);
        if line.len() > limit {
            return Err(io::Error::other("log record too large"));
        }
        let previous = store.earliest;
        let result = store.append(now, &line);
        if previous != store.earliest {
            self.control.wake();
        }
        result
    }
}

impl Write for BoundedLogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            if byte == b'\n' {
                self.commit()?;
            } else if self.pending.len() < MAX_WRITE_BYTES {
                self.pending.push(byte);
            } else {
                self.truncated = true;
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for BoundedLogWriter {
    fn drop(&mut self) {
        self.control.stop();
    }
}

#[cfg(test)]
pub(crate) fn payload(line: &str) -> &str {
    let (stamp, body) = line.strip_prefix('[').unwrap().split_once("] ").unwrap();
    assert!(stamp.parse::<u64>().unwrap() > 0);
    body
}

#[cfg(test)]
#[path = "bounded_log_tests.rs"]
mod tests;
