//! Dashboard-owned asset inventory. A catalog generation authorizes at most one
//! attempt and never changes the recording destination.
use super::local_engine::Supervisor;
use crate::storage::EchoStorage;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex},
};
use uuid::Uuid;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod process;

type Catalog = BTreeMap<String, &'static str>;
const REFUSED: &str = "apple_speech_request_refused";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    locale: String,
    generation: String,
    revision: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    operation_id: String,
    locale: String,
    phase: &'static str,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Snapshot {
    sequence: u64,
    availability: &'static str,
    locales: Catalog,
    generation: Option<String>,
    revision: Option<u64>,
    operation: Option<Operation>,
    outcome: Option<&'static str>,
}

#[derive(Default)]
struct State {
    current: Snapshot,
    owner: u64,
    reading: Option<u64>,
    closed: bool,
}

impl State {
    fn advance(&mut self) -> Snapshot {
        self.current.sequence += 1;
        self.current.clone()
    }

    fn refresh(&mut self, catalog: Result<Catalog>, revision: Option<u64>) -> Snapshot {
        self.current.availability = catalog.as_ref().err().copied().unwrap_or("available");
        self.current.generation =
            (catalog.is_ok() && revision.is_some()).then(|| Uuid::new_v4().to_string());
        self.current.revision = revision;
        self.current.locales = catalog.unwrap_or_default();
        self.current.operation = None;
        self.advance()
    }

    fn active(&mut self, id: &str) -> Result<&mut Operation> {
        self.current
            .operation
            .as_mut()
            .filter(|op| !self.closed && op.operation_id == id)
            .ok_or(REFUSED)
    }
}

#[derive(Default)]
pub(crate) struct AppleSpeech {
    state: Mutex<State>,
    changed: Condvar,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    helper: std::sync::Arc<process::Helper>,
}

#[derive(Clone)]
pub(crate) struct Recognition {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    helper: std::sync::Arc<process::Helper>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    locale: String,
}

fn revision(storage: &EchoStorage) -> Option<u64> {
    storage.read_settings().ok().map(|s| s.revision)
}

impl AppleSpeech {
    pub(crate) fn recognition(&self, locale: &str) -> Recognition {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let _ = locale;
        Recognition {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            helper: self.helper.clone(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            locale: locale.to_owned(),
        }
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(crate) fn installed(&self, _locale: &str) -> bool {
        false
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn catalog(&self, _owner: Option<u64>) -> Result<Catalog> {
        Err("unsupported")
    }

    pub(crate) fn read(&self, storage: &EchoStorage) -> Result<Snapshot> {
        let mut state = self.state.lock().unwrap();
        let owner = state.owner;
        let shared = state.reading == Some(owner);
        state = self
            .changed
            .wait_while(state, |s| {
                s.reading.is_some() && !s.closed && owner == s.owner
            })
            .unwrap();
        if state.closed || state.owner != owner {
            return Err(REFUSED);
        }
        if shared || state.current.operation.is_some() {
            return Ok(state.current.clone());
        }
        state.reading = Some(owner);
        state.current.generation = None;
        drop(state);
        let catalog = self.catalog(Some(owner));
        let revision = revision(storage);
        let mut state = self.state.lock().unwrap();
        state.reading = None;
        self.changed.notify_all();
        if state.closed || state.owner != owner {
            return Err(REFUSED);
        }
        state.current.outcome = None;
        Ok(state.refresh(catalog, revision))
    }

    pub(crate) fn install(
        &self,
        approval: Approval,
        storage: &EchoStorage,
        engine: &Supervisor,
        mut publish: impl FnMut(Snapshot),
    ) -> Result<Snapshot> {
        if revision(storage) != Some(approval.revision) {
            return Err(REFUSED);
        }
        let id = Uuid::new_v4().to_string();
        let initial = {
            let _admission = engine.transition().map_err(|_| REFUSED)?;
            let mut state = self.state.lock().unwrap();
            let current = &state.current;
            if state.closed
                || state.reading.is_some()
                || current.operation.is_some()
                || current.generation.as_ref() != Some(&approval.generation)
                || current.revision != Some(approval.revision)
                || current.locales.get(&approval.locale) != Some(&"supported")
            {
                return Err(REFUSED);
            }
            state.current.generation = None;
            state.current.outcome = None;
            state.current.operation = Some(Operation {
                operation_id: id.clone(),
                locale: approval.locale.clone(),
                phase: "installing",
            });
            state.advance()
        };
        publish(initial);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let outcome = self
            .attempt(&id, &approval, storage, engine)
            .unwrap_or_else(|e| if e == "refused" { e } else { "failed" });
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let outcome = "refused";
        let refreshing = {
            let mut state = self.state.lock().unwrap();
            state.active(&id)?.phase = "refreshing";
            state.advance()
        };
        publish(refreshing);
        let catalog = self.catalog(None);
        let revision = revision(storage);
        let mut state = self.state.lock().unwrap();
        state.active(&id)?;
        state.current.outcome = Some(
            if outcome == "installed"
                && catalog.as_ref().ok().and_then(|c| c.get(&approval.locale)) != Some(&"installed")
            {
                "failed"
            } else {
                outcome
            },
        );
        Ok(state.refresh(catalog, revision))
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<Snapshot> {
        let mut state = self.state.lock().unwrap();
        let op = state.active(id)?;
        if op.phase != "installing" {
            return Err(REFUSED);
        }
        op.phase = "cancelling";
        Ok(state.advance())
    }

    pub(crate) fn owner_gone(&self) {
        let mut state = self.state.lock().unwrap();
        state.owner += 1;
        self.changed.notify_all();
        state.current.generation = None;
        if let Some(op) = &mut state.current.operation {
            if op.phase == "installing" {
                op.phase = "cancelling";
            }
        }
        state.current.sequence += 1;
    }

    pub(crate) fn shutdown(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.helper.shutdown();
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
impl AppleSpeech {
    pub(crate) fn fixture(path: std::path::PathBuf, supported: bool) -> Self {
        let mut speech = Self::default();
        std::sync::Arc::get_mut(&mut speech.helper).unwrap().fixture = Some((path, supported));
        speech
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests;
