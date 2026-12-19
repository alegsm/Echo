use super::{
    manifest::{MODEL, RUNTIME},
    Ready,
};
use crate::services::local_engine::Supervisor;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Read,
    Setup,
    Use,
    Stop,
    Off,
    Remove,
    Cancel,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Envelope {
    pub sequence: u64,
    pub generation: String,
    pub operation_id: Option<String>,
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
        Self {
            sequence: 0,
            generation: uuid(),
            operation_id: None,
            state: if supported { "missing" } else { "unavailable" },
            selected: false,
            installed: false,
            progress: None,
            model_bytes: MODEL.1,
            runtime_bytes: RUNTIME.iter().map(|e| e.1).sum(),
            import_location: supported
                .then_some("~/Library/Application Support/app.echostt.desktop/polish/import"),
            error_code: (!supported).then_some("unsupported_platform"),
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[derive(Clone)]
pub(crate) struct Polish(Envelope);
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
impl Polish {
    pub fn new(
        _: PathBuf,
        _: Arc<Supervisor>,
        _: impl Fn(Envelope) + Send + Sync + 'static,
    ) -> Self {
        Self(Envelope::default())
    }
    pub fn request(&self, action: Action, _: &str) -> Result<Envelope, &'static str> {
        if action == Action::Read {
            Ok(self.0.clone())
        } else {
            Err("unsupported_platform")
        }
    }
    pub fn ready(&self) -> Option<Arc<Ready>> {
        None
    }
    pub fn close(&self) {}
    pub fn wait(&self) {}
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use supported::Polish;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod supported {
    use super::super::{
        files::{Identity, Result, Store},
        process::Engine,
        Cancellation,
    };
    use super::*;
    use std::{
        sync::{Condvar, Mutex},
        time::Duration,
    };

    #[derive(Clone)]
    pub(crate) struct Polish(Arc<Manager>);
    struct Manager {
        store: Store,
        admission: Arc<Supervisor>,
        state: Mutex<State>,
        idle: Condvar,
        emit: Box<dyn Fn(Envelope) + Send + Sync>,
    }
    #[derive(Default)]
    struct State {
        status: Envelope,
        proof: Option<Identity>,
        worker: Option<Arc<Cancellation>>,
        ready: Option<Arc<Ready>>,
        closed: bool,
        inspecting: bool,
        #[cfg(test)]
        pid: Option<u32>,
    }
    impl State {
        fn changed(&mut self) -> Envelope {
            self.status.sequence += 1;
            self.status.clone()
        }
        fn rotate(&mut self) -> Envelope {
            self.status.generation = uuid();
            self.changed()
        }
        fn revoke(&mut self) {
            if let Some(ready) = self.ready.take() {
                ready.revoke()
            }
            if let Some(worker) = &self.worker {
                worker.cancel()
            }
        }
        fn resting(&self) -> &'static str {
            if self.proof.is_some() {
                "installed"
            } else {
                "missing"
            }
        }
        fn inventory(&mut self, found: Result<Option<Identity>>) -> Option<Envelope> {
            let (proof, error) = match found {
                Ok(None)
                    if self.proof.is_none()
                        && matches!(
                            self.status.error_code,
                            Some("invalid_files" | "installation_changed")
                        ) =>
                {
                    (None, None)
                }
                Ok(proof) if proof == self.proof => return None,
                Ok(_) if self.proof.is_some() => (None, Some("installation_changed")),
                Ok(proof) => (proof, None),
                Err(e) if self.proof.is_none() && self.status.error_code == Some(e) => return None,
                Err(e) => (None, Some(e)),
            };
            self.revoke();
            self.proof = proof;
            self.status.installed = self.proof.is_some();
            self.status.error_code = error;
            self.status.state = if error.is_some() {
                "failed"
            } else {
                self.resting()
            };
            Some(self.rotate())
        }
    }

    impl Polish {
        pub fn new(
            root: PathBuf,
            admission: Arc<Supervisor>,
            emit: impl Fn(Envelope) + Send + Sync + 'static,
        ) -> Self {
            Self(Arc::new(Manager {
                store: Store::new(root),
                admission,
                state: Mutex::default(),
                idle: Condvar::new(),
                emit: Box::new(emit),
            }))
        }
        fn lock(&self) -> std::sync::MutexGuard<'_, State> {
            self.0.state.lock().unwrap()
        }
        pub fn ready(&self) -> Option<Arc<Ready>> {
            self.lock().ready.clone()
        }
        pub fn close(&self) {
            let mut state = self.lock();
            state.closed = true;
            state.revoke();
        }
        pub fn wait(&self) {
            let _result =
                self.0
                    .idle
                    .wait_timeout_while(self.lock(), Duration::from_secs(4), |s| {
                        s.worker.is_some()
                    });
        }
        fn read(&self) -> Result<Envelope> {
            let mut state = self.lock();
            if state.closed {
                return Err("busy");
            }
            if state.inspecting || state.status.operation_id.is_some() {
                return Ok(state.status.clone());
            }
            state.inspecting = true;
            let sequence = state.status.sequence;
            drop(state);
            let found = self.0.store.inspect(&|| !self.lock().closed);
            let mut state = self.lock();
            state.inspecting = false;
            if !state.closed && sequence == state.status.sequence {
                if let Some(event) = state.inventory(found) {
                    drop(state);
                    (self.0.emit)(event.clone());
                    return Ok(event);
                }
            }
            Ok(state.status.clone())
        }

        pub fn request(&self, action: Action, proof: &str) -> Result<Envelope> {
            use Action::*;
            if action == Read {
                return self.read();
            }
            let mut state = self.lock();
            if state.closed {
                return Err("busy");
            }
            if action == Cancel {
                if state.status.operation_id.as_deref() != Some(proof) {
                    return Err("stale_generation");
                }
                if !matches!(state.status.state, "setting_up" | "starting") {
                    return Err("busy");
                }
            } else if state.status.generation != proof {
                return Err("stale_generation");
            }
            if matches!(action, Stop | Off | Cancel) {
                if matches!(state.status.state, "removing" | "stopping") {
                    return Err("busy");
                }
                if action == Off {
                    state.status.selected = false;
                }
                state.revoke();
                state.status.progress = None;
                if state.worker.is_some() {
                    state.status.state = "stopping";
                    state.status.operation_id.get_or_insert_with(uuid);
                } else {
                    state.status.state = state.resting();
                    state.status.error_code = None;
                }
                let event = state.rotate();
                drop(state);
                (self.0.emit)(event.clone());
                return Ok(event);
            }
            if state.worker.is_some() || state.inspecting {
                return Err("busy");
            }
            if action == Setup && state.proof.is_some() {
                return Err("busy");
            }
            if action != Setup && state.proof.is_none() {
                return Err(match state.status.error_code {
                    Some(e @ ("invalid_files" | "installation_changed")) => e,
                    _ => "import_missing",
                });
            }
            let serial = self.0.admission.transition().map_err(|_| "busy")?.serial();
            let cancel = Arc::new(Cancellation::default());
            state.worker = Some(cancel.clone());
            state.status.state = match action {
                Setup => "setting_up",
                Use => "starting",
                Remove => "removing",
                _ => unreachable!(),
            };
            state.status.error_code = None;
            state.status.operation_id = Some(uuid());
            state.status.progress = (action == Setup).then_some(0);
            let identity = state.proof.clone();
            let event = state.rotate();
            drop(state);
            let owner = self.clone();
            if std::thread::Builder::new()
                .name("echo-polish".into())
                .spawn(move || {
                    let result = owner.work(action, serial, identity, &cancel);
                    owner.finish(result);
                })
                .is_err()
            {
                self.finish(Err("io_failed"));
                return Err("io_failed");
            }
            (self.0.emit)(event.clone());
            Ok(event)
        }

        // Validate on both sides of filesystem publication. The serial catches
        // even a capture which has already ended while we were outside the gate.
        fn publish(&self, serial: u64, commit: impl FnOnce(&mut State)) -> Result<()> {
            let mut state = self.lock();
            let gate = self.0.admission.transition().map_err(|_| "busy")?;
            if state.closed || state.worker.as_ref().unwrap().cancelled() || gate.serial() != serial
            {
                return Err("busy");
            }
            commit(&mut state);
            Ok(())
        }
        fn progress(&self, n: u8) {
            let mut state = self.lock();
            if state.status.progress.is_some_and(|last| last < n) {
                state.status.progress = Some(n);
                let event = state.changed();
                drop(state);
                (self.0.emit)(event);
            }
        }

        fn work(
            &self,
            action: Action,
            serial: u64,
            identity: Option<Identity>,
            cancel: &Cancellation,
        ) -> Result<()> {
            let store = &self.0.store;
            let live = || !cancel.cancelled();
            if action == Action::Setup {
                let (mut stage, proof) = store.stage(&live, |n| self.progress(n))?;
                self.publish(serial, |_| {})?;
                stage.publish()?;
                store.check(&proof)?;
                self.publish(serial, |s| {
                    stage.retain();
                    s.proof = Some(proof);
                    s.status.progress = None;
                    s.status.installed = true;
                    s.status.state = "installed";
                    s.status.operation_id = None;
                })?;
                return Ok(());
            }
            let expected = identity.ok_or("invalid_files")?;
            if action == Action::Remove {
                if store.inspect(&live)?.as_ref() != Some(&expected) {
                    return Err("installation_changed");
                }
                self.publish(serial, |_| {})?;
                let mut isolated = store.isolate(&expected)?;
                if let Err(e) = self.publish(serial, |s| {
                    s.proof = None;
                    s.status.selected = false;
                }) {
                    isolated.publish()?;
                    return Err(e);
                }
                return isolated.remove();
            }
            let (mut engine, ready) = Engine::start(store, &expected, cancel, || {
                store.check(&expected)?;
                self.publish(serial, |_| {})
            })?;
            store.check(&expected)?;
            let mut event = None;
            self.publish(serial, |s| {
                s.ready = Some(ready.clone());
                s.status.state = "active";
                s.status.selected = true;
                s.status.operation_id = None;
                #[cfg(test)]
                {
                    s.pid = Some(engine.pid());
                }
                event = Some(s.rotate());
            })?;
            (self.0.emit)(event.unwrap());
            engine.monitor(cancel);
            ready.revoke();
            if live() {
                Err("engine_lost")
            } else {
                Ok(())
            }
        }
        fn finish(&self, result: Result<()>) {
            let mut state = self.lock();
            let stopped = state.worker.take().unwrap().cancelled();
            state.ready = None;
            #[cfg(test)]
            {
                state.pid = None;
            }
            let error = if stopped {
                state.status.error_code
            } else {
                result.err()
            };
            if matches!(error, Some("invalid_files" | "installation_changed")) {
                state.proof = None;
            }
            state.status.installed = state.proof.is_some();
            state.status.error_code = error;
            state.status.state = if error.is_some() {
                "failed"
            } else {
                state.resting()
            };
            state.status.operation_id = None;
            state.status.progress = None;
            let event = state.rotate();
            self.0.idle.notify_all();
            drop(state);
            (self.0.emit)(event);
        }

        #[cfg(test)]
        pub(super) fn fixture(&mut self) -> &mut Store {
            &mut Arc::get_mut(&mut self.0).unwrap().store
        }
        #[cfg(test)]
        pub(super) fn pid(&self) -> Option<u32> {
            self.lock().pid
        }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "lifecycle_tests.rs"]
mod tests;
