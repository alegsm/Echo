use super::{
    hosted,
    manifest::{ModelId, MODEL, RUNTIME, S1},
    Activation, Grant, HostedModel, Ready,
};
use crate::services::{
    credentials::{polish::ResolvedKey, CredentialService},
    local_engine::Supervisor,
};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Read,
    Setup,
    Download,
    Use,
    Stop,
    Off,
    Remove,
    Cancel,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    generation: String,
    state: &'static str,
    installed: bool,
    downloaded_bytes: u64,
    total_bytes: u64,
    model_bytes: u64,
    runtime_bytes: u64,
    error_code: Option<&'static str>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
struct Models<T> {
    onivo: T,
    s1: T,
}

impl<T> std::ops::Index<ModelId> for Models<T> {
    type Output = T;
    fn index(&self, id: ModelId) -> &T {
        match id {
            ModelId::Onivo => &self.onivo,
            ModelId::S1 => &self.s1,
        }
    }
}
impl<T> std::ops::IndexMut<ModelId> for Models<T> {
    fn index_mut(&mut self, id: ModelId) -> &mut T {
        match id {
            ModelId::Onivo => &mut self.onivo,
            ModelId::S1 => &mut self.s1,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Envelope {
    pub sequence: u64,
    pub generation: String,
    pub operation_id: Option<String>,
    operation_model_id: Option<ModelId>,
    selected_model_id: Option<ModelId>,
    active_model_id: Option<ModelId>,
    models: Models<Row>,
    hosted: Option<Grant>,
    archive_bytes: u64,
    pub state: &'static str,
    pub selected: bool,
    pub installed: bool,
    pub progress: Option<u8>,
    model_bytes: u64,
    runtime_bytes: u64,
    import_location: Option<&'static str>,
    pub error_code: Option<&'static str>,
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Default for Envelope {
    fn default() -> Self {
        let supported = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        let state = if supported { "missing" } else { "unavailable" };
        let error_code = (!supported).then_some("unsupported_platform");
        let runtime_bytes = RUNTIME.iter().map(|e| e.1).sum();
        let row = |model_bytes| Row {
            generation: uuid(),
            state,
            installed: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            model_bytes,
            runtime_bytes,
            error_code,
        };
        Self {
            sequence: 0,
            generation: uuid(),
            operation_id: None,
            operation_model_id: None,
            selected_model_id: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            archive_bytes: super::manifest::ARCHIVE.1,
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            archive_bytes: 0,
            active_model_id: None,
            hosted: None,
            models: Models {
                onivo: row(MODEL.1),
                s1: row(S1.1),
            },
            state,
            selected: false,
            installed: false,
            progress: None,
            model_bytes: MODEL.1,
            runtime_bytes,
            import_location: supported
                .then_some("~/Library/Application Support/app.echostt.desktop/polish/import"),
            error_code,
        }
    }
}

#[cfg(test)]
pub(super) use shared::LiveConsent;
pub(crate) use shared::{Polish, WeakPolish};

mod shared {
    use super::super::Cancellation;
    use crate::storage::{EchoStorage, PolishPreferences, StorageError, Strength};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, Weak,
    };
    type Result<T> = std::result::Result<T, &'static str>;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use super::super::{
        files::{download::Partial, Identity, Store},
        process::Engine,
    };
    use super::*;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use std::{
        sync::Condvar,
        time::{Duration, Instant},
    };
    use ModelId::Onivo;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use ModelId::S1;

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn other(id: ModelId) -> ModelId {
        if id == Onivo {
            S1
        } else {
            Onivo
        }
    }

    #[derive(Clone)]
    pub(crate) struct Polish(Arc<Manager>);
    type Emitter = Arc<dyn Fn(Envelope) + Send + Sync>;
    pub(crate) struct WeakPolish(Weak<Manager>);

    /// What the user agreed to send, each on its own. One does not stand for the other.
    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(in super::super) struct LiveConsent {
        pub final_text: bool,
        pub drafts: bool,
    }

    impl WeakPolish {
        pub fn upgrade(&self) -> Option<Polish> {
            self.0.upgrade().map(Polish)
        }
    }

    struct Manager {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        store: Store,
        admission: Arc<Supervisor>,
        state: Mutex<State>,
        /// Whether `State::ready` holds a permitted model. A recording that starts while AI
        /// Correction is off reads only this, because another task can hold the lock for as long as
        /// a database write takes.
        active: Arc<AtomicBool>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        idle: Condvar,
        emit: Mutex<Option<Emitter>>,
        slot: Arc<tokio::sync::Semaphore>,
        #[cfg(test)]
        transport: hosted::Mock,
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[derive(Default, Clone, PartialEq, Eq)]
    struct Inventory {
        install: Option<Identity>,
        partial: Option<Partial>,
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    impl Inventory {
        fn read(store: &Store, cached: &Self, live: &dyn Fn() -> bool) -> Result<Self> {
            let install = store.cached(cached.install.as_ref(), live)?;
            let partial = if install.is_none() {
                store.partial(cached.partial.as_ref(), live)?
            } else {
                None
            };
            Ok(Self { install, partial })
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    struct Job {
        action: Action,
        id: ModelId,
        serial: u64,
        cancel: Arc<Cancellation>,
        inventory: Inventory,
        reuse: Option<Identity>,
    }

    #[derive(Default)]
    struct State {
        status: Envelope,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        inventory: Models<Inventory>,
        worker: Option<(Action, Arc<Cancellation>)>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        setup: Option<Arc<()>>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        sealed: bool,
        runner: Option<Arc<Cancellation>>,
        /// Changes only through `set_ready`.
        ready: Option<Arc<Ready>>,
        active: Arc<AtomicBool>,
        /// How many hosted models were activated.
        activations: u64,
        /// The last of them that ended. Every earlier one ended before it.
        ended: tokio::sync::watch::Sender<u64>,
        closed: bool,
        inspecting: bool,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        last_progress: Option<Instant>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        #[cfg(test)]
        pid: Option<u32>,
    }

    impl State {
        fn changed(&mut self) -> Envelope {
            let e = &mut self.status;
            e.sequence += 1;
            let row = &e.models.onivo;
            e.installed = row.installed;
            e.selected = e.selected_model_id == Some(Onivo);
            e.state = match row.state {
                "partial" => "missing",
                "downloading" | "verifying" => "setting_up",
                state => state,
            };
            if matches!(row.state, "downloading" | "verifying") {
                e.progress = Some((100 * row.downloaded_bytes / row.total_bytes.max(1)) as u8);
            } else if e.state != "setting_up" {
                e.progress = None;
            }
            e.error_code = match row.error_code {
                Some("network_failed" | "insufficient_space") => Some("io_failed"),
                Some("download_invalid") => Some("invalid_files"),
                code => code,
            };
            e.clone()
        }
        fn rotate(&mut self) -> Envelope {
            self.status.generation = uuid();
            self.status.models.onivo.generation = uuid();
            self.status.models.s1.generation = uuid();
            self.changed()
        }
        /// Answers what it replaced.
        fn set_ready(&mut self, ready: Option<Arc<Ready>>) -> Option<Arc<Ready>> {
            self.active.store(ready.is_some(), Ordering::Release);
            std::mem::replace(&mut self.ready, ready)
        }
        fn revoke(&mut self) {
            if let Some(ready) = self.set_ready(None) {
                ready.revoke();
                if let Some(activation) = ready.activation() {
                    self.ended.send_replace(activation);
                }
            }
            if let Some(grant) = &mut self.status.hosted {
                grant.active = false;
            }
            self.status.active_model_id = None;
            if let Some(runner) = &self.runner {
                runner.cancel();
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn settle(&mut self, id: ModelId, error: Option<&'static str>, store: &Store) {
            let reuse = self.inventory[other(id)].install.is_some();
            let inventory = &self.inventory[id];
            let row = &mut self.status.models[id];
            row.installed = inventory.install.is_some();
            row.error_code = error;
            row.downloaded_bytes = inventory.partial.as_ref().map_or(0, Partial::bytes);
            row.total_bytes = inventory.partial.as_ref().map_or(0, |p| {
                store.model.1
                    + if !reuse || p.needs_archive() {
                        store.archive.1
                    } else {
                        0
                    }
            });
            row.state = if error.is_some() {
                "failed"
            } else if row.installed {
                "installed"
            } else if inventory.partial.is_some() {
                "partial"
            } else {
                "missing"
            };
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn observed(&mut self, id: ModelId, found: Result<Inventory>, store: &Store) -> bool {
            let old = &self.inventory[id];
            let error = self.status.models[id].error_code;
            let (next, error) = match found {
                Ok(next)
                    if *old == next
                        && !(next == Inventory::default()
                            && matches!(
                                error,
                                Some("invalid_files" | "installation_changed" | "download_invalid")
                            )) =>
                {
                    return false
                }
                Ok(_) if old.install.is_some() || old.partial.is_some() => {
                    (Inventory::default(), Some("installation_changed"))
                }
                Ok(next) => (next, None),
                Err(code) if *old == Inventory::default() && error == Some(code) => return false,
                Err(code) => (Inventory::default(), Some(code)),
            };
            if self.status.active_model_id == Some(id) {
                self.revoke();
            }
            self.inventory[id] = next;
            self.settle(id, error, store);
            true
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn begin(&mut self, id: ModelId, phase: &'static str) -> Envelope {
            self.status.operation_id = Some(uuid());
            self.status.operation_model_id = Some(id);
            self.status.models[id].state = phase;
            self.status.models[id].error_code = None;
            self.last_progress = None;
            self.rotate()
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn end(&mut self) {
            self.status.operation_id = None;
            self.status.operation_model_id = None;
            self.worker = None;
            self.setup = None;
            self.sealed = false;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn owns(&self, job: &Job) -> bool {
            self.worker
                .as_ref()
                .is_some_and(|(_, cancel)| Arc::ptr_eq(cancel, &job.cancel))
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn credential_setup_excludes_local_setup_but_not_inventory() {
        let root = tempfile::tempdir().unwrap();
        let gate = Arc::new(Supervisor::default());
        let service = Polish::new(root.path().to_owned(), gate.clone(), |event| {
            assert!(
                event.operation_id.is_none(),
                "setup admitted before worker launch"
            );
        });
        let _lease = gate.reserve_polish_setup().unwrap();
        let status = service.request(Action::Read, "").unwrap();
        assert_eq!(
            service
                .request(Action::Setup, &status.generation)
                .unwrap_err(),
            "busy"
        );
        for id in [Onivo, S1] {
            assert_eq!(
                service
                    .request_model(Action::Download, id, &status.models[id].generation)
                    .unwrap_err(),
                "busy"
            );
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn only_shutdown_bounds_a_stalled_reap() {
        use std::sync::mpsc;
        for close in [true, false] {
            let service = Polish::new(PathBuf::new(), Arc::default(), |_| {});
            service.lock().runner = Some(Arc::default());
            if close {
                service.close();
            }
            let waiting = service.clone();
            let (tx, rx) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                waiting.wait();
                tx.send(()).unwrap();
            });
            let returned = rx.recv_timeout(Duration::from_secs(3)).is_ok();
            service.lock().runner = None;
            service.0.idle.notify_all();
            waiter.join().unwrap();
            assert_eq!(returned, close);
        }
    }

    impl Polish {
        pub fn new(
            root: PathBuf,
            admission: Arc<Supervisor>,
            emit: impl Fn(Envelope) + Send + Sync + 'static,
        ) -> Self {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            let _ = root;
            let active = Arc::new(AtomicBool::default());
            Self(Arc::new(Manager {
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                store: Store::new(root),
                admission,
                state: Mutex::new(State {
                    active: active.clone(),
                    ..Default::default()
                }),
                active,
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                idle: Condvar::new(),
                emit: Mutex::new(Some(Arc::new(emit))),
                slot: Arc::new(tokio::sync::Semaphore::new(1)),
                #[cfg(test)]
                transport: Default::default(),
            }))
        }
        fn emit(&self, event: Envelope) {
            let emit = self.0.emit.lock().unwrap().clone();
            if let Some(emit) = emit {
                emit(event);
            }
        }

        /// Follows the last hosted activation that ended, whatever ended it, until `close`. A reader
        /// waits outside the locks of whoever ends one.
        pub fn ended(&self) -> tokio::sync::watch::Receiver<u64> {
            self.lock().ended.subscribe()
        }

        pub fn downgrade(&self) -> WeakPolish {
            WeakPolish(Arc::downgrade(&self.0))
        }

        pub fn save_preferences(
            &self,
            storage: &EchoStorage,
            next: PolishPreferences,
            generation: &str,
            confirmation: Option<&str>,
        ) -> Result<PolishPreferences> {
            // No activation can consume the old generation between commit and publication.
            let _setup = self.0.admission.reserve_polish_setup()?;
            // History acquires storage before the job registry. A live job can
            // hold the registry while checking the manager's grant.
            let mut db = storage.lock().map_err(|_| "io_failed")?;
            let mut state = self.lock();
            if state.closed || state.status.generation != generation {
                return Err("stale_generation");
            }
            let required = state
                .status
                .hosted
                .as_ref()
                .filter(|g| g.active && next.strength == Strength::Custom)
                .map(|g| g.grant_id.as_str());
            if required != confirmation {
                return Err("stale_generation");
            }
            let saved = next.save(&mut db).map_err(|error| match error {
                StorageError::RevisionConflict { .. } => "revision_conflict",
                _ => "io_failed",
            })?;
            let event = state.rotate();
            drop(state);
            drop(db);
            self.emit(event);
            Ok(saved)
        }

        /// Permits `model` for the final text of a recording only.
        pub fn use_hosted(
            &self,
            credentials: &CredentialService,
            storage: &EchoStorage,
            model: HostedModel,
            generation: &str,
            credential_generation: String,
        ) -> Result<Envelope> {
            let row = credential_generation;
            self.activate_hosted(credentials, storage, model, generation, row, false)
        }

        /// Permits `model` for drafts as well. The app does not offer that yet.
        #[cfg(test)]
        pub(in super::super) fn use_hosted_live(
            &self,
            credentials: &CredentialService,
            storage: &EchoStorage,
            model: HostedModel,
            (generation, credential_generation): (&str, String),
            consent: LiveConsent,
        ) -> Result<Envelope> {
            if !(consent.final_text && consent.drafts) {
                return Err("invalid_request");
            }
            let row = credential_generation;
            self.activate_hosted(credentials, storage, model, generation, row, true)
        }

        /// The only way to a hosted permission. `drafts` is part of it from here on.
        fn activate_hosted(
            &self,
            credentials: &CredentialService,
            storage: &EchoStorage,
            model: HostedModel,
            generation: &str,
            credential_generation: String,
            drafts: bool,
        ) -> Result<Envelope> {
            let setup = self.0.admission.reserve_polish_setup()?;
            let transition = self.0.admission.transition().map_err(|_| "busy")?;
            let grant = Grant {
                model_id: model,
                provider: model.provider(),
                credential_generation,
                grant_id: uuid(),
                active: true,
            };
            let transport = hosted::Transport::new(
                #[cfg(test)]
                self.0.transport.clone(),
            )?;
            let event = credentials.permit(storage, &grant, |manager, reader| {
                let mut s = self.lock();
                if !Arc::ptr_eq(&manager.0, &self.0)
                    || s.closed
                    || s.inspecting
                    || s.runner.is_some()
                    || s.status.operation_id.is_some()
                {
                    return Err("busy");
                }
                if s.status.generation != generation {
                    return Err("stale_generation");
                }
                let sender =
                    hosted::Sender::new(grant.clone(), reader, self.0.slot.clone(), transport);
                s.revoke();
                s.status.selected_model_id = None;
                s.status.hosted = Some(grant.clone());
                s.activations += 1;
                let serial = s.activations;
                let ready = Ready::hosted(sender, Activation { serial, drafts });
                s.set_ready(Some(ready));
                Ok(s.rotate())
            })?;
            drop(transition);
            drop(setup);
            self.emit(event.clone());
            Ok(event)
        }

        /// Asks the provider once whether `key` may use `model`. It turns nothing on.
        pub async fn check_key(
            &self,
            model: HostedModel,
            key: &ResolvedKey,
        ) -> Result<Option<bool>> {
            let transport = hosted::Transport::new(
                #[cfg(test)]
                self.0.transport.clone(),
            )?;
            hosted::check_key(transport, model, key).await
        }

        pub fn allows(&self, grant: &Grant, ready: &Ready, deadline: tokio::time::Instant) -> bool {
            let s = self.lock();
            !s.closed
                && s.status.hosted.as_ref() == Some(grant)
                && s.ready.as_deref().is_some_and(|r| std::ptr::eq(r, ready))
                && !ready.cancel.cancelled()
                && tokio::time::Instant::now() < deadline
        }

        // Credential callers hold the authority. Return publication to the caller
        // so neither lock is held when the dashboard receives the event.
        pub fn invalidate(
            &self,
            row: &str,
            failed: Option<&Grant>,
        ) -> Option<impl FnOnce() + use<>> {
            let mut s = self.lock();
            let grant = s.status.hosted.as_ref()?;
            if grant.credential_generation != row || failed.is_some_and(|g| g != grant) {
                return None;
            }
            if grant.active {
                s.revoke();
            }
            s.status.hosted = None;
            let event = s.rotate();
            let this = self.clone();
            Some(move || this.emit(event))
        }

        pub fn revoke_hosted(&self, generation: &str, grant_id: &str) -> Result<Envelope> {
            let mut s = self.lock();
            if s.closed
                || s.status.generation != generation
                || s.status
                    .hosted
                    .as_ref()
                    .is_none_or(|g| g.grant_id != grant_id)
            {
                return Err("stale_generation");
            }
            if s.status.hosted.take().unwrap().active {
                s.revoke();
            }
            let event = s.rotate();
            drop(s);
            self.emit(event.clone());
            Ok(event)
        }

        #[cfg(test)]
        pub fn mock_transport(&self, send: hosted::SendRequest) {
            assert!(self.0.transport.set(send).is_ok());
        }

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        pub fn wait(&self) {}
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        fn read(&self) -> Result<Envelope> {
            let s = self.lock();
            if s.closed {
                return Err("busy");
            }
            Ok(s.status.clone())
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        fn dispatch(&self, _: Action, _: Option<ModelId>, _: &str) -> Result<Envelope> {
            Err("unsupported_platform")
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, State> {
            self.0.state.lock().unwrap()
        }
        /// The permitted model. While AI Correction is off this waits for nothing.
        pub fn ready(&self) -> Option<Arc<Ready>> {
            if !self.0.active.load(Ordering::Acquire) {
                return None;
            }
            self.lock().ready.clone()
        }
        /// Runs `act` while another task holds the lock.
        #[cfg(test)]
        pub fn while_locked(&self, act: impl FnOnce()) {
            let _held = self.lock();
            act();
        }
        /// Sends no status from here, as after `close`, so a test can follow another event alone.
        #[cfg(test)]
        pub fn silence_status(&self) {
            self.0.emit.lock().unwrap().take();
        }
        /// Permits `ready` as a started local model does, and ends the model before it.
        #[cfg(test)]
        pub fn permit_fixture(&self, ready: Arc<Ready>) {
            let mut s = self.lock();
            s.revoke();
            s.set_ready(Some(ready));
        }
        pub fn close(&self) {
            let mut s = self.lock();
            s.closed = true;
            s.status.hosted = None;
            self.0.emit.lock().unwrap().take();
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            self.0.idle.notify_all();
            s.revoke();
            // Nothing is activated from here. Who follows `ended` reads the last end and stops.
            drop(std::mem::take(&mut s.ended));
            if let Some((_, worker)) = &s.worker {
                worker.cancel();
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        pub fn wait(&self) {
            // Drain file operations completely. Only shutdown may stop waiting for
            // the owner (including a cancelled startup) while its thread reaps.
            let busy = |s: &mut State| s.worker.is_some() || s.runner.is_some() || s.inspecting;
            let state = self
                .0
                .idle
                .wait_while(self.lock(), |s| {
                    s.inspecting
                        || s.worker
                            .as_ref()
                            .is_some_and(|(action, _)| *action != Action::Use)
                        || (!s.closed && busy(s))
                })
                .unwrap();
            if state.closed {
                drop(
                    self.0
                        .idle
                        .wait_timeout_while(state, Duration::from_secs(2), busy),
                );
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn read(&self) -> Result<Envelope> {
            let mut s = self.lock();
            if s.closed {
                return Err("busy");
            }
            if s.inspecting || s.status.operation_id.is_some() {
                return Ok(s.status.clone());
            }
            s.inspecting = true;
            let sequence = s.status.sequence;
            let cache = s.inventory.clone();
            drop(s);
            let found = [Onivo, S1].map(|id| {
                let store = self.0.store.for_model(id);
                let result = Inventory::read(&store, &cache[id], &|| !self.lock().closed);
                (id, store, result)
            });
            let mut s = self.lock();
            s.inspecting = false;
            self.0.idle.notify_all();
            let mut changed = false;
            if !s.closed && s.status.sequence == sequence {
                for (id, store, result) in found {
                    changed |= s.observed(id, result, &store);
                }
            }
            if changed {
                for id in [Onivo, S1] {
                    if s.inventory[id].partial.is_some() {
                        let error = s.status.models[id].error_code;
                        s.settle(id, error, &self.0.store.for_model(id));
                    }
                }
                let event = s.rotate();
                drop(s);
                self.emit(event.clone());
                return Ok(event);
            }
            Ok(s.status.clone())
        }

        pub fn request(&self, action: Action, proof: &str) -> Result<Envelope> {
            if action == Action::Read {
                return self.read();
            }
            if action == Action::Off {
                let mut s = self.lock();
                if s.closed {
                    return Err("busy");
                }
                if s.status.generation != proof {
                    return Err("stale_generation");
                }
                if s.status.hosted.as_ref().is_some_and(|g| g.active) {
                    s.revoke();
                    let event = s.rotate();
                    drop(s);
                    self.emit(event.clone());
                    return Ok(event);
                }
            }
            self.dispatch(action, None, proof)
        }

        pub fn request_model(&self, action: Action, id: ModelId, proof: &str) -> Result<Envelope> {
            self.dispatch(action, Some(id), proof)
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn dispatch(
            &self,
            action: Action,
            target: Option<ModelId>,
            proof: &str,
        ) -> Result<Envelope> {
            use Action::*;
            let mut s = self.lock();
            if s.closed {
                return Err("busy");
            }
            if action == Cancel {
                if s.status.operation_id.as_deref() != Some(proof) {
                    return Err("stale_generation");
                }
                let id = s.status.operation_model_id.ok_or("busy")?;
                if s.sealed
                    || !matches!(
                        s.status.models[id].state,
                        "setting_up" | "starting" | "downloading" | "verifying"
                    )
                {
                    return Err("busy");
                }
                s.worker.as_ref().ok_or("busy")?.1.cancel();
                s.status.models[id].state = "stopping";
                let event = s.rotate();
                drop(s);
                self.emit(event.clone());
                return Ok(event);
            }
            let expected =
                target.map_or(&s.status.generation, |id| &s.status.models[id].generation);
            if expected != proof {
                return Err("stale_generation");
            }
            let id = if action == Off {
                s.status.selected_model_id.unwrap_or(Onivo)
            } else {
                target.unwrap_or(Onivo)
            };
            let busy = s.status.operation_id.is_some() || s.inspecting;
            if matches!(action, Stop | Off) {
                if busy || (action == Stop && s.status.active_model_id != Some(id)) {
                    return Err("busy");
                }
                if action == Off {
                    s.status.selected_model_id = None;
                }
                s.revoke();
                let event = if s.runner.is_some() {
                    s.begin(id, "stopping")
                } else {
                    s.settle(id, None, &self.0.store.for_model(id));
                    s.rotate()
                };
                drop(s);
                self.emit(event.clone());
                return Ok(event);
            }
            let inv = s.inventory[id].clone();
            let admit = || {
                if busy
                    || (action == Use && s.runner.is_some())
                    || (action == Remove && s.status.selected_model_id == Some(id))
                {
                    return Err("busy");
                }
                match action {
                    Setup | Download
                        if inv.install.is_some() || (action == Setup && inv.partial.is_some()) =>
                    {
                        return Err("busy")
                    }
                    Use | Remove
                        if inv.install.is_none()
                            && !(action == Remove && target.is_some() && inv.partial.is_some()) =>
                    {
                        return Err(match s.status.models[id].error_code {
                            Some(e @ ("invalid_files" | "installation_changed")) => e,
                            _ => "import_missing",
                        });
                    }
                    _ => {}
                }
                let setup = self.0.admission.reserve_polish_setup()?;
                let serial = self.0.admission.transition().map_err(|_| "busy")?.serial();
                Ok((serial, setup))
            };
            let (serial, setup) = match admit() {
                Ok(serial) => serial,
                Err(e) => {
                    if action == Remove && target.is_some() {
                        let event = s.rotate();
                        drop(s);
                        self.emit(event);
                    }
                    return Err(e);
                }
            };
            let job = Arc::new(Job {
                action,
                id,
                serial,
                cancel: Arc::default(),
                inventory: inv,
                reuse: s.inventory[other(id)].install.clone(),
            });
            s.setup = Some(setup);
            s.worker = Some((action, job.cancel.clone()));
            let phase = match action {
                Setup => {
                    s.status.progress = Some(0);
                    "setting_up"
                }
                Download => {
                    let store = self.0.store.for_model(id);
                    let archive = job.reuse.is_none()
                        || job
                            .inventory
                            .partial
                            .as_ref()
                            .is_some_and(Partial::needs_archive);
                    s.status.models[id].total_bytes =
                        store.model.1 + if archive { store.archive.1 } else { 0 };
                    "downloading"
                }
                Use => {
                    s.revoke();
                    "starting"
                }
                Remove => "removing",
                _ => unreachable!(),
            };
            let event = s.begin(id, phase);
            drop(s);
            let owner = self.clone();
            let task = job.clone();
            self.emit(event.clone());
            if std::thread::Builder::new()
                .name("echo-polish".into())
                .spawn(move || {
                    let result = owner.work(&task);
                    owner.finish(&task, result);
                })
                .is_err()
            {
                self.finish(&job, Err("io_failed"));
                return Err("io_failed");
            }
            Ok(event)
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn fence(&self, job: &Job, commit: impl FnOnce(&mut State)) -> Result<()> {
            let mut s = self.lock();
            let gate = self.0.admission.transition().map_err(|_| "busy")?;
            if s.closed || !s.owns(job) || job.cancel.cancelled() || gate.serial() != job.serial {
                return Err("busy");
            }
            commit(&mut s);
            Ok(())
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn progress(&self, job: &Job, verify: bool, bytes: u64, total: u64) {
            let mut s = self.lock();
            if !s.owns(job) || job.cancel.cancelled() || s.closed {
                return;
            }
            let row = &mut s.status.models[job.id];
            let phase = verify && row.state != "verifying";
            let reset = job.action != Action::Setup
                && (bytes < row.downloaded_bytes || total != row.total_bytes);
            if job.action == Action::Setup {
                if s.status.progress == Some(bytes as u8) {
                    return;
                }
                s.status.progress = Some(bytes as u8);
            } else {
                if !phase && !reset && bytes == row.downloaded_bytes {
                    return;
                }
                row.downloaded_bytes = bytes;
                row.total_bytes = total;
                if verify {
                    row.state = "verifying";
                }
            }
            let event = s.changed();
            if !phase
                && !reset
                && bytes != total
                && s.last_progress
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(200))
            {
                return;
            }
            s.last_progress = Some(Instant::now());
            drop(s);
            self.emit(event);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn work(&self, job: &Job) -> Result<()> {
            let store = self.0.store.for_model(job.id);
            let live = || !job.cancel.cancelled();
            self.fence(job, |_| {})?;
            match job.action {
                Action::Setup | Action::Download => {
                    let (mut stage, identity, partial) = if job.action == Action::Setup {
                        let (stage, identity) =
                            store.stage(&live, |n| self.progress(job, false, n.into(), 100))?;
                        (stage, identity, None)
                    } else {
                        let source = self.0.store.for_model(other(job.id));
                        let reuse = job.reuse.as_ref().map(|proof| (&source, proof));
                        let mut retained = job.inventory.partial.clone();
                        let result = store.download(
                            &mut retained,
                            reuse,
                            &job.cancel,
                            |verify, n, total| self.progress(job, verify, n, total),
                        );
                        if let Some(proof) = retained {
                            let valid = store.retained(&proof);
                            let mut s = self.lock();
                            if s.owns(job) {
                                s.inventory[job.id].partial = valid.is_ok().then_some(proof);
                            }
                            valid?;
                        }
                        let (stage, identity, partial) = result?;
                        (stage, identity, Some(partial))
                    };
                    self.fence(job, |s| s.sealed = true)?;
                    stage.publish(job.id.install())?;
                    store.check(&identity)?;
                    self.fence(job, |s| {
                        stage.retain();
                        s.inventory[job.id] = Inventory {
                            install: Some(identity),
                            partial: None,
                        };
                    })?;
                    if let Some(proof) = partial {
                        store.isolate_partial(&proof)?.remove()?;
                    }
                    Ok(())
                }
                Action::Remove => {
                    let (mut stage, source) = if let Some(expected) = &job.inventory.install {
                        if store.inspect(&live)?.as_ref() != Some(expected) {
                            return Err("installation_changed");
                        }
                        self.fence(job, |_| {})?;
                        (store.isolate(expected)?, job.id.install())
                    } else {
                        let expected = job.inventory.partial.as_ref().ok_or("invalid_files")?;
                        if store.partial(None, &live)?.as_ref() != Some(expected) {
                            return Err("installation_changed");
                        }
                        self.fence(job, |_| {})?;
                        (store.isolate_partial(expected)?, job.id.partial())
                    };
                    if let Err(e) = self.fence(job, |s| s.inventory[job.id] = Inventory::default())
                    {
                        stage.publish(source)?;
                        return Err(e);
                    }
                    stage.remove()
                }
                Action::Use => {
                    let expected = job.inventory.install.as_ref().ok_or("invalid_files")?;
                    let (mut engine, ready) = Engine::start(&store, expected, &job.cancel, || {
                        store.check(expected)?;
                        self.fence(job, |_| {})
                    })?;
                    store.check(expected)?;
                    let mut event = None;
                    self.fence(job, |s| {
                        s.set_ready(Some(ready.clone()));
                        s.runner = Some(job.cancel.clone());
                        s.status.active_model_id = Some(job.id);
                        s.status.selected_model_id = Some(job.id);
                        s.status.models[job.id].state = "active";
                        s.end();
                        #[cfg(test)]
                        {
                            s.pid = Some(engine.pid());
                        }
                        event = Some(s.rotate());
                    })?;
                    self.emit(event.unwrap());
                    engine.monitor(&job.cancel);
                    ready.revoke();
                    drop(engine);
                    self.reaped(job);
                    Ok(())
                }
                _ => unreachable!(),
            }
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn reaped(&self, job: &Job) {
            let mut s = self.lock();
            if !s
                .runner
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &job.cancel))
            {
                return;
            }
            s.runner = None;
            s.set_ready(None);
            s.status.active_model_id = None;
            #[cfg(test)]
            {
                s.pid = None;
            }
            if s.status.operation_model_id == Some(job.id) && s.worker.is_none() {
                s.end();
            }
            let error = if job.cancel.cancelled() {
                s.status.models[job.id].error_code
            } else {
                Some("engine_lost")
            };
            s.settle(job.id, error, &self.0.store.for_model(job.id));
            let event = s.rotate();
            self.0.idle.notify_all();
            drop(s);
            self.emit(event);
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        fn finish(&self, job: &Job, result: Result<()>) {
            let store = self.0.store.for_model(job.id);
            let mut s = self.lock();
            if !s.owns(job) {
                return;
            }
            let mut error = if job.cancel.cancelled() {
                None
            } else {
                result.err()
            };
            if job.action == Action::Download {
                if error == Some("busy") && s.inventory[job.id].partial.is_some() {
                    error = None;
                }
            } else if matches!(
                error,
                Some("invalid_files" | "installation_changed" | "download_invalid")
            ) {
                s.inventory[job.id] = Inventory::default();
            }
            s.settle(job.id, error, &store);
            let second = other(job.id);
            if s.inventory[second].partial.is_some() {
                let error = s.status.models[second].error_code;
                s.settle(second, error, &self.0.store.for_model(second));
            }
            s.end();
            let event = s.rotate();
            self.0.idle.notify_all();
            drop(s);
            self.emit(event);
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        #[cfg(test)]
        pub(super) fn fixture(&mut self) -> &mut Store {
            &mut Arc::get_mut(&mut self.0).unwrap().store
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        #[cfg(test)]
        pub(super) fn pid(&self) -> Option<u32> {
            self.lock().pid
        }
    }
}
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "lifecycle_tests.rs"]
mod tests;
