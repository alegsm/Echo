//! Each variant owns its files and writer. Only an explicit download may contact the network.
mod catalog;
mod files;
mod operation;
#[cfg(test)]
mod tests;
mod transport;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) use transport::{allowed, header, response_offset};

pub(crate) use catalog::ModelId;
use catalog::{Model, Q4, Q8};
use files::{Inventory, Paths, Stamp};
use operation::Operation;
use serde::Serialize;
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    task::Waker,
    thread,
    time::Instant,
};
use uuid::Uuid;

const CHUNK: usize = 64 * 1024;
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Error {
    UnsafePath,
    Conflict,
    Filesystem,
    Busy,
    Space,
    Http,
    Redirect,
    Protocol,
    Overflow,
    Incomplete,
    Network,
    Timeout,
    Checksum,
    Cancelled,
    Interrupted,
    Worker,
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Filesystem
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Missing,
    Partial,
    DiscardRequired,
    Downloading,
    Verifying,
    Cancelling,
    PresentUnverified,
    Installed,
    Invalid,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    state: Phase,
    downloaded_bytes: u64,
    total_bytes: u64,
    generation: String,
    operation_id: Option<String>,
    error: Option<Error>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Envelope {
    model_id: ModelId,
    sequence: u64,
    engine_available: bool,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<Model>,
}

pub(crate) enum Action {
    Read,
    Download,
    Verify,
    Cancel(String),
    Discard(String),
    Remove(String),
}

struct Active {
    id: Uuid,
    partial: bool,
    phase: Phase,
    bytes: u64,
    last_progress: Instant,
    sealed: bool,
    stop: Option<Error>,
    waiting: Option<Waker>,
}

#[derive(Default)]
struct State {
    leases: Arc<()>,
    active: Option<Active>,
    shutdown: bool,
    sequence: u64,
    generation: Uuid,
    observed: Option<Result<Inventory>>,
    checked: Option<(Stamp, bool)>,
    error: Option<Error>,
}

impl State {
    fn invalidate(&mut self) {
        self.generation = Uuid::new_v4();
        self.error = None;
        self.sequence += 1;
    }

    fn refresh(&mut self, paths: &Paths) {
        if self.active.is_some() {
            return;
        }
        let files = paths.inventory();
        if self.observed != Some(files) {
            self.invalidate();
            self.observed = Some(files);
            let installed = files.ok().and_then(|f| f.installed);
            self.checked = self.checked.filter(|(stamp, _)| Some(*stamp) == installed);
        }
    }

    fn phase(&self, total: u64) -> (Phase, u64) {
        if let Some(active) = &self.active {
            return (active.phase, active.bytes);
        }
        let Some(Ok(files)) = self.observed else {
            return (Phase::Unavailable, 0);
        };
        if let Some(part) = files.partial {
            if files.installed.is_some() || part.bytes > total {
                return (Phase::DiscardRequired, part.bytes);
            }
            return (Phase::Partial, part.bytes);
        }
        let Some(file) = files.installed else {
            return (Phase::Missing, 0);
        };
        let phase = if file.bytes != total {
            Phase::Invalid
        } else {
            match self.checked {
                Some((_, true)) => Phase::Installed,
                Some((_, false)) => Phase::Invalid,
                None => Phase::PresentUnverified,
            }
        };
        (phase, file.bytes)
    }

    fn snapshot(&self, model: Model) -> Envelope {
        let total = model.bytes;
        let (state, downloaded_bytes) = self.phase(total);
        Envelope {
            model_id: model.model_id,
            sequence: self.sequence,
            engine_available: super::local_engine::available(),
            status: Status {
                state,
                downloaded_bytes,
                total_bytes: total,
                generation: self.generation.to_string(),
                operation_id: self
                    .active
                    .as_ref()
                    .filter(|a| a.partial && a.stop.is_none() && !a.sealed)
                    .map(|a| a.id.to_string()),
                error: self.observed.and_then(Result::err).or(self.error),
            },
            catalog: None,
        }
    }
}

pub(crate) struct LocalModels {
    pub(crate) engine: Arc<super::local_engine::Supervisor>,
    q4: Arc<ModelFiles>,
    q8: Arc<ModelFiles>,
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    helper: Option<PathBuf>,
}

struct ModelFiles {
    root: PathBuf,
    model: Model,
    state: Mutex<State>,
    idle: Condvar,
    reserved_bytes: Arc<Mutex<u64>>,
    #[cfg(test)]
    fixture: tests::Fixture,
}

type Publish = Arc<dyn Fn(Envelope) + Send + Sync>;

impl LocalModels {
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn fixture(
        root: PathBuf,
        source: Option<&std::path::Path>,
        helper: PathBuf,
    ) -> Arc<Self> {
        let mut manager = Self::new(root);
        manager.helper = Some(helper);
        let q4 = Arc::get_mut(&mut manager.q4).unwrap();
        let paths = Paths::new(&q4.root, q4.model);
        std::fs::create_dir_all(&paths.directory).unwrap();
        if let Some(source) = source {
            assert!(std::fs::copy(source, paths.directory.join(q4.model.filename)).is_ok());
        } else {
            q4.model = tests::SMALL;
            std::fs::write(paths.directory.join(q4.model.filename), b"abc").unwrap();
            let q8 = Arc::get_mut(&mut manager.q8).unwrap();
            q8.model = tests::SMALL_Q8;
            std::fs::write(paths.directory.join(q8.model.filename), b"wxyz").unwrap();
        }
        Arc::new(manager)
    }

    pub fn new(root: PathBuf) -> Self {
        let reserved_bytes = Arc::new(Mutex::new(0));
        Self {
            engine: Arc::default(),
            q4: Arc::new(ModelFiles::new(root.clone(), Q4, reserved_bytes.clone())),
            q8: Arc::new(ModelFiles::new(root, Q8, reserved_bytes)),
            #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
            helper: None,
        }
    }

    /// Whether the helper that runs both models is there. A fixture has a helper of its own.
    pub(crate) fn helper_available(&self) -> bool {
        #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
        if let Some(helper) = &self.helper {
            return super::local_engine::usable(helper);
        }
        super::local_engine::available()
    }

    fn files(&self, id: ModelId) -> &Arc<ModelFiles> {
        match id {
            ModelId::Q4 => &self.q4,
            ModelId::Q8 => &self.q8,
        }
    }

    pub fn request(&self, id: ModelId, action: Action, publish: Publish) -> Result<Envelope> {
        self.files(id).request(action, publish)
    }

    pub fn shutdown(&self) {
        for files in [&self.q4, &self.q8] {
            files.interrupt();
        }
        if self.engine.shutdown().is_err() {
            log::error!("Local engine shutdown failed");
        }
        // A sealed writer must finish publishing before another session
        // can inspect or resume either file.
        for files in [&self.q4, &self.q8] {
            drop(
                files
                    .idle
                    .wait_while(files.lock(), |s| s.active.is_some())
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }
}

impl ModelFiles {
    fn new(root: PathBuf, model: Model, reserved_bytes: Arc<Mutex<u64>>) -> Self {
        Self {
            root,
            model,
            state: Mutex::default(),
            idle: Condvar::new(),
            reserved_bytes,
            #[cfg(test)]
            fixture: Default::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn interrupt(&self) {
        let mut state = self.lock();
        state.shutdown = true;
        if let Some(active) = state
            .active
            .as_mut()
            .filter(|a| !a.sealed && a.stop.is_none())
        {
            active.stop = Some(Error::Interrupted);
            let wake = active.waiting.take();
            drop(state);
            if let Some(waker) = wake {
                waker.wake();
            }
        }
    }

    // Called on a blocking thread. Hold the admission lock across inspection
    // and deletion so a confirmation can only consume the generation it saw.
    pub fn request(self: &Arc<Self>, action: Action, publish: Publish) -> Result<Envelope> {
        let paths = Paths::new(&self.root, self.model);
        let total = self.model.bytes;
        let mut state = self.lock();
        state.refresh(&paths);
        if matches!(action, Action::Read) {
            let mut reply = state.snapshot(self.model);
            reply.catalog = Some(self.model);
            return Ok(reply);
        }
        if state.shutdown {
            return Err(Error::Interrupted);
        }
        if let Action::Cancel(id) = action {
            let active = state
                .active
                .as_mut()
                .filter(|a| a.partial && !a.sealed && a.stop.is_none() && a.id.to_string() == id)
                .ok_or(Error::Conflict)?;
            active.stop = Some(Error::Cancelled);
            active.phase = Phase::Cancelling;
            let wake = active.waiting.take();
            state.sequence += 1;
            let reply = state.snapshot(self.model);
            drop(state);
            if let Some(waker) = wake {
                waker.wake();
            }
            publish(reply.clone());
            return Ok(reply);
        }
        if state.active.is_some() {
            return Err(Error::Busy);
        }
        let files = state.observed.ok_or(Error::Conflict)??;
        let partial = matches!(action, Action::Discard(_));
        if let Action::Discard(generation) | Action::Remove(generation) = action {
            if !partial && Arc::strong_count(&state.leases) > 1 {
                return Err(Error::Busy);
            }
            // A partial takes precedence, even when both leaves exist.
            // Its discard confirmation can never authorize removing the install.
            if partial != files.partial.is_some() || generation != state.generation.to_string() {
                return Err(Error::Conflict);
            }
            let stamp = if partial {
                files.partial
            } else {
                files.installed
            }
            .ok_or(Error::Conflict)?;
            let result = paths.delete(stamp, partial);
            // Consume the confirmation even if deletion left the file intact.
            state.observed = None;
            state.refresh(&paths);
            state.error = result.err();
            let reply = state.snapshot(self.model);
            drop(state);
            publish(reply.clone());
            return Ok(reply);
        }
        let (phase, bytes) = state.phase(total);
        let operation_phase = match (action, phase) {
            (Action::Download, Phase::Missing | Phase::Partial) if bytes < total => {
                Phase::Downloading
            }
            (Action::Verify, Phase::Partial | Phase::PresentUnverified) if bytes == total => {
                Phase::Verifying
            }
            _ => return Err(Error::Conflict),
        };
        let id = Uuid::new_v4();
        state.invalidate();
        state.active = Some(Active {
            id,
            partial: files.installed.is_none(),
            phase: operation_phase,
            bytes,
            last_progress: Instant::now(),
            sealed: false,
            stop: None,
            waiting: None,
        });
        let op = Operation {
            manager: self.clone(),
            paths,
            model: self.model,
            id,
            publish: publish.clone(),
        };
        if thread::Builder::new().spawn(move || op.run(files)).is_err() {
            state.active = None;
            state.error = Some(Error::Worker);
        }
        let reply = state.snapshot(self.model);
        drop(state);
        publish(reply.clone());
        Ok(reply)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Point {
    Written,
    Hash,
    BeforePublish,
    Publishing,
}

#[cfg(test)]
impl ModelFiles {
    fn reach(&self, point: Point) -> Result<()> {
        if let Some(hook) = &self.fixture.hook {
            hook(point)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Reservation {
    models: Arc<LocalModels>,
    id: ModelId,
    _pin: Arc<()>,
}

pub(crate) struct VerifiedModel {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) id: ModelId,
    _pin: Arc<()>,
    paths: Paths,
    opened: files::Opened,
}

impl LocalModels {
    pub(crate) fn reserve(self: &Arc<Self>, id: ModelId) -> Reservation {
        Reservation {
            models: self.clone(),
            id,
            _pin: self.files(id).lock().leases.clone(),
        }
    }
}

impl Reservation {
    pub(crate) fn id(&self) -> ModelId {
        self.id
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn supervisor(&self) -> Arc<super::local_engine::Supervisor> {
        self.models.engine.clone()
    }
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn helper(&self) -> Option<PathBuf> {
        self.models.helper.clone()
    }

    // Only a blocking worker opens or verifies the descriptor. A cached digest
    // belongs to the complete file stamp, never to the filename alone.
    pub(crate) fn verify(&self, live: impl Fn() -> bool) -> Result<VerifiedModel> {
        let manager = self.models.files(self.id);
        let paths = Paths::new(&manager.root, manager.model);
        let (stamp, cached) = {
            let mut state = manager.lock();
            state.refresh(&paths);
            if state.active.is_some() || state.shutdown {
                return Err(Error::Busy);
            }
            let stamp = state
                .observed
                .ok_or(Error::Conflict)??
                .installed
                .ok_or(Error::Conflict)?;
            (stamp, state.checked == Some((stamp, true)))
        };
        let mut opened = paths.installed(stamp)?;
        if !cached {
            let result = operation::hash_model(
                &paths,
                manager.model,
                &mut opened,
                false,
                || {
                    if live() && !manager.lock().shutdown {
                        Ok(())
                    } else {
                        Err(Error::Interrupted)
                    }
                },
                || Ok(()),
            );
            let mut state = manager.lock();
            state.refresh(&paths);
            if state.observed.ok_or(Error::Conflict)??.installed != Some(stamp) {
                return Err(Error::Conflict);
            }
            if matches!(result, Ok(()) | Err(Error::Checksum)) {
                state.checked = Some((stamp, result.is_ok()));
                state.sequence += 1;
            }
            result?;
        }
        let verified = VerifiedModel {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            id: manager.model.model_id,
            _pin: self._pin.clone(),
            paths,
            opened,
        };
        verified.check()?;
        Ok(verified)
    }
}

impl VerifiedModel {
    // MAP_SHARED leaves a same-user write race between checks. Compare both
    // descriptor and path to the original digest's stamp, including ctime.
    pub(crate) fn check(&self) -> Result<()> {
        self.paths.check(&self.opened, false)
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn file(&self) -> &std::fs::File {
        &self.opened.file
    }
}
