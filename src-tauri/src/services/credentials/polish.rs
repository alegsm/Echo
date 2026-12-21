//! In-memory observations only. No Polish setup operation grants permission to send text.
use super::{service_name, validate_api_key, CredentialService, CredentialStore, ProviderId};
use crate::services::polish::{Grant, Polish, WeakPolish};
use crate::{services::local_engine::Supervisor, storage::EchoStorage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Groq,
    Anthropic,
    Mistral,
}
impl Provider {
    // The dashboard selects a provider, never an arbitrary model or account.
    // Qwen and GPT-OSS share Groq, Haiku and Sonnet share Anthropic, and
    // Ministral uses Mistral.
    fn account(self) -> &'static str {
        match self {
            Self::Groq => "polish-groq",
            Self::Anthropic => "polish-anthropic",
            Self::Mistral => "polish-mistral",
        }
    }
    fn speech(self) -> Option<ProviderId> {
        match self {
            Self::Groq => Some(ProviderId::GroqWhisperTurbo),
            Self::Mistral => Some(ProviderId::MistralVoxtral3),
            Self::Anthropic => None,
        }
    }
    fn for_speech(id: ProviderId) -> Option<Self> {
        [Self::Groq, Self::Mistral]
            .into_iter()
            .find(|p| p.speech() == Some(id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    Dedicated,
    Transcription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Presence {
    Unknown,
    Missing,
    Saved,
    Invalid,
    Unavailable,
}

#[derive(Clone, Serialize)]
struct Entry {
    provider: Provider,
    source: Source,
    presence: Presence,
    generation: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    operation_id: String,
    provider: Provider,
    source: Source,
    action: &'static str,
    phase: &'static str,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    sequence: u64,
    entries: [Entry; 5],
    operation: Option<Operation>,
    error_code: Option<&'static str>,
}

pub(crate) enum Action {
    Inspect,
    Create(String),
    Replace(String),
    Delete,
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Observation {
    presence: Presence,
    identity: Option<[u8; 32]>,
}

impl Observation {
    fn absent(presence: Presence) -> Self {
        Self {
            presence,
            identity: None,
        }
    }
}

struct Record {
    entry: Entry,
    identity: Option<[u8; 32]>,
    inspected: bool,
    writers: usize,
}

impl Record {
    fn new(provider: Provider, source: Source) -> Self {
        Self {
            entry: Entry {
                provider,
                source,
                presence: Presence::Unknown,
                generation: uuid(),
            },
            identity: None,
            inspected: false,
            writers: 0,
        }
    }
    fn set(&mut self, observation: Observation, inspected: bool) {
        self.entry.generation = uuid();
        self.entry.presence = observation.presence;
        self.identity = observation.identity;
        self.inspected = inspected;
    }
    fn revoke(&mut self) {
        self.set(Observation::absent(Presence::Unknown), false);
    }
}

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

struct State {
    sequence: u64,
    records: [Record; 5],
    operation: Option<Operation>,
    error: Option<&'static str>,
    closed: bool,
}

impl Default for State {
    fn default() -> Self {
        use Provider::*;
        use Source::*;
        Self {
            sequence: 0,
            operation: None,
            error: None,
            closed: false,
            records: [
                Record::new(Groq, Dedicated),
                Record::new(Groq, Transcription),
                Record::new(Anthropic, Dedicated),
                Record::new(Mistral, Dedicated),
                Record::new(Mistral, Transcription),
            ],
        }
    }
}

impl State {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            sequence: self.sequence,
            entries: self.records.each_ref().map(|r| r.entry.clone()),
            operation: self.operation.clone(),
            error_code: self.error,
        }
    }
    fn changed(&mut self) -> Snapshot {
        self.sequence += 1;
        self.snapshot()
    }
    fn index(&self, provider: Provider, source: Source) -> Result<usize> {
        self.records
            .iter()
            .position(|r| r.entry.provider == provider && r.entry.source == source)
            .ok_or("invalid_request")
    }
    fn check(&self, job: &Job) -> Result<()> {
        if self.closed {
            return Err("closed");
        }
        let op = self
            .operation
            .as_ref()
            .filter(|op| op.operation_id == job.id)
            .ok_or("stale_generation")?;
        if op.phase == "cancelling" {
            return Err("cancelled");
        }
        if self.records[job.index].entry.generation != job.generation {
            return Err("stale_generation");
        }
        Ok(())
    }
}

pub(crate) struct Job {
    _setup: Arc<()>,
    id: String,
    generation: String,
    index: usize,
    provider: Provider,
    source: Source,
    serial: u64,
    expected: Option<[u8; 32]>,
    action: Action,
}

type Emitter = Arc<dyn Fn(Snapshot) + Send + Sync>;
type Publication = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(crate) struct Authority {
    state: Mutex<State>,
    emit: Mutex<Option<Emitter>>,
    manager: OnceLock<WeakPolish>,
}

pub(crate) struct SpeechChange<'a> {
    authority: &'a Authority,
    notify: Option<Publication>,
    index: usize,
}
impl Drop for SpeechChange<'_> {
    fn drop(&mut self) {
        let mut state = self.authority.state.lock().unwrap();
        let row = &mut state.records[self.index];
        row.writers -= 1;
        if row.writers == 0 && !state.closed {
            let event = state.changed();
            drop(state);
            self.authority.publish(event);
        } else {
            drop(state);
        }
        if let Some(notify) = self.notify.take() {
            notify();
        }
    }
}

impl Authority {
    pub fn bind(&self, manager: &Polish) {
        let _ = self.manager.set(manager.downgrade());
    }

    fn manager(&self) -> Option<Polish> {
        self.manager.get()?.upgrade()
    }

    fn invalidate(&self, row: &Record) -> Option<Publication> {
        let publish = self.manager()?.invalidate(&row.entry.generation, None)?;
        Some(Box::new(publish))
    }

    pub fn with_saved<T>(
        &self,
        grant: &Grant,
        check: impl FnOnce(Polish, [u8; 32]) -> Result<T>,
    ) -> Result<T> {
        let state = self.state.lock().unwrap();
        let row = &state.records[state.index(grant.provider, grant.source)?];
        if state.closed
            || row.writers != 0
            || row.entry.generation != grant.credential_generation
            || row.entry.presence != Presence::Saved
        {
            return Err("stale_generation");
        }
        check(
            self.manager().ok_or("closed")?,
            row.identity.ok_or("stale_generation")?,
        )
    }

    fn reject(&self, grant: &Grant, reason: Presence) {
        let mut state = self.state.lock().unwrap();
        let Ok(index) = state.index(grant.provider, grant.source) else {
            return;
        };
        let row = &mut state.records[index];
        if row.entry.generation != grant.credential_generation {
            return;
        }
        let Some(notify) = self
            .manager()
            .and_then(|m| m.invalidate(&grant.credential_generation, Some(grant)))
        else {
            return;
        };
        row.set(Observation::absent(reason), false);
        let event = state.changed();
        drop(state);
        notify();
        self.publish(event)
    }

    pub fn observe(&self, emit: impl Fn(Snapshot) + Send + Sync + 'static) {
        *self.emit.lock().unwrap() = Some(Arc::new(emit));
    }
    fn publish(&self, event: Snapshot) {
        let sink = self.emit.lock().unwrap().clone();
        if let Some(emit) = sink {
            emit(event)
        }
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        let state = self.state.lock().unwrap();
        if state.closed {
            return Err("closed");
        }
        Ok(state.snapshot())
    }
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        self.emit.lock().unwrap().take();
        state.operation = None;
        for row in &mut state.records {
            drop(self.invalidate(row));
            row.revoke()
        }
    }
    // Never retain the authority lock while waiting for speech I/O or SQLite.
    pub fn speech_change(&self, id: ProviderId) -> Option<SpeechChange<'_>> {
        let provider = Provider::for_speech(id)?;
        let mut state = self.state.lock().unwrap();
        let index = state.index(provider, Source::Transcription).ok()?;
        Some(self.begin_change(&mut state, index))
    }
    fn begin_change(&self, state: &mut State, index: usize) -> SpeechChange<'_> {
        let row = &mut state.records[index];
        let notify = if row.writers == 0 {
            let notify = self.invalidate(row);
            row.revoke();
            state.sequence += 1;
            notify
        } else {
            None
        };
        state.records[index].writers += 1;
        SpeechChange {
            authority: self,
            notify,
            index,
        }
    }
    pub(super) fn observe_speech(&self, id: ProviderId, key: &str) -> Option<SpeechChange<'_>> {
        let provider = Provider::for_speech(id)?;
        let identity = Some(fingerprint(key));
        let mut state = self.state.lock().unwrap();
        let index = state.index(provider, Source::Transcription).unwrap();
        let inspecting = state
            .operation
            .as_ref()
            .is_some_and(|op| op.provider == provider && op.source == Source::Transcription);
        let row = &state.records[index];
        let changed = row.inspected && row.identity != identity;
        (inspecting || changed).then(|| self.begin_change(&mut state, index))
    }
    pub fn begin(
        &self,
        gate: &Supervisor,
        provider: Provider,
        source: Source,
        generation: &str,
        action: Action,
    ) -> Result<Job> {
        if source == Source::Transcription
            && (provider.speech().is_none() || !matches!(action, Action::Inspect))
        {
            return Err("invalid_request");
        }
        let setup = gate.reserve_polish_setup().map_err(|_| {
            if self.state.lock().unwrap().closed {
                "closed"
            } else {
                "busy"
            }
        })?;
        let transition = gate.transition().map_err(|_| "busy")?;
        let serial = transition.serial();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("closed");
        }
        if state.operation.is_some() {
            return Err("busy");
        }
        let index = state.index(provider, source)?;
        let row = &mut state.records[index];
        if row.writers != 0 {
            return Err("busy");
        }
        if row.entry.generation != generation {
            return Err("stale_generation");
        }
        let present = row.inspected && row.identity.is_some();
        let name = match &action {
            Action::Inspect => "inspect",
            Action::Create(_) if row.inspected && row.entry.presence == Presence::Missing => {
                "create"
            }
            Action::Replace(_) if present => "replace",
            Action::Delete if present => "delete",
            _ => return Err("stale_generation"),
        };
        let expected = row.identity;
        let notify = self.invalidate(row);
        row.revoke();
        let job = Job {
            _setup: setup,
            index,
            id: uuid(),
            generation: row.entry.generation.clone(),
            provider,
            source,
            serial,
            expected,
            action,
        };
        state.operation = Some(Operation {
            operation_id: job.id.clone(),
            provider,
            source,
            action: name,
            phase: "checking",
        });
        state.error = None;
        let event = state.changed();
        drop(state);
        drop(transition);
        if let Some(notify) = notify {
            notify();
        }
        self.publish(event);
        Ok(job)
    }
    pub fn cancel(&self, id: &str) -> Result<Snapshot> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("closed");
        }
        let op = state
            .operation
            .as_mut()
            .filter(|op| op.operation_id == id)
            .ok_or("stale_generation")?;
        if matches!(op.phase, "committing" | "verifying") {
            return Err("committed");
        }
        op.phase = "cancelling";
        let event = state.changed();
        drop(state);
        self.publish(event.clone());
        Ok(event)
    }
}

fn dedicated_service() -> &'static str {
    static SERVICE: OnceLock<String> = OnceLock::new();
    SERVICE.get_or_init(|| format!("{}.polish", service_name()))
}

fn fingerprint(key: &str) -> [u8; 32] {
    static SALT: OnceLock<Uuid> = OnceLock::new();
    Sha256::new()
        .chain_update(SALT.get_or_init(Uuid::new_v4).as_bytes())
        .chain_update((key.len() as u64).to_be_bytes())
        .chain_update(key.as_bytes())
        .finalize()
        .into()
}

pub(crate) type Markers =
    Arc<dyn Fn(ProviderId) -> std::result::Result<(), Presence> + Send + Sync>;

pub(crate) fn check_markers(db: &EchoStorage, id: ProviderId) -> std::result::Result<(), Presence> {
    let settings = db
        .read_settings()
        .map_err(|_| Presence::Unavailable)?
        .settings;
    if settings.provider_key_saved.get(id.as_str()) != Some(&true) {
        return Err(Presence::Missing);
    }
    if settings
        .provider_key_statuses
        .get(id.as_str())
        .is_some_and(|v| v == "invalid")
    {
        return Err(Presence::Invalid);
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Reader {
    authority: Arc<Authority>,
    store: Arc<dyn CredentialStore + Send + Sync>,
    identity: [u8; 32],
}

impl Reader {
    pub fn allows(
        &self,
        grant: &Grant,
        ready: &crate::services::polish::Ready,
        deadline: tokio::time::Instant,
    ) -> bool {
        self.authority
            .with_saved(grant, |manager, identity| {
                Ok(identity == self.identity && manager.allows(grant, ready, deadline))
            })
            .unwrap_or(false)
    }

    pub fn reject(&self, grant: &Grant, reason: Presence) {
        self.authority.reject(grant, reason)
    }

    pub fn lookup(
        &self,
        grant: &Grant,
        markers: Option<Markers>,
        live: impl Fn() -> bool,
    ) -> std::result::Result<String, Presence> {
        if !live() {
            return Err(Presence::Unknown);
        }
        let (service, account) = match grant.source {
            Source::Dedicated => (dedicated_service(), grant.provider.account()),
            Source::Transcription => {
                let id = grant.provider.speech().ok_or(Presence::Invalid)?;
                markers.as_ref().ok_or(Presence::Unavailable)?(id)?;
                (service_name(), id.as_str())
            }
        };
        // Release the job's storage accessor before a potentially stalled OS prompt.
        drop(markers);
        if !live() {
            return Err(Presence::Unknown);
        }
        let key = self
            .store
            .read_item(service, account)
            .map_err(|_| Presence::Unavailable)?
            .ok_or(Presence::Missing)?;
        if fingerprint(&key) != self.identity {
            return Err(Presence::Unknown);
        }
        validate_api_key(&key)
            .map(str::to_owned)
            .map_err(|_| Presence::Invalid)
    }
}

impl CredentialService {
    pub fn reader(&self, identity: [u8; 32]) -> Reader {
        Reader {
            authority: self.polish.clone(),
            store: self.store.clone(),
            identity,
        }
    }
    fn sample(&self, db: &EchoStorage, job: &Job) -> Result<Observation> {
        let item = match job.source {
            Source::Dedicated => self
                .store
                .read_item(dedicated_service(), job.provider.account()),
            Source::Transcription => {
                let id = job.provider.speech().ok_or("invalid_request")?;
                match check_markers(db, id) {
                    Ok(()) => (),
                    Err(Presence::Unavailable) => return Err("io_failed"),
                    Err(presence) => return Ok(Observation::absent(presence)),
                }
                self.store.read(service_name(), id)
            }
        }
        .map_err(|_| "io_failed")?;
        Ok(match item {
            None => Observation::absent(Presence::Missing),
            Some(key) => Observation {
                presence: if validate_api_key(&key).is_ok() {
                    Presence::Saved
                } else {
                    Presence::Invalid
                },
                identity: Some(fingerprint(&key)),
            },
        })
    }

    fn work(&self, db: &EchoStorage, gate: &Supervisor, job: &Job) -> Result<Observation> {
        self.polish.state.lock().unwrap().check(job)?;
        let before = self.sample(db, job)?;
        self.polish.state.lock().unwrap().check(job)?;
        let key = match &job.action {
            Action::Inspect => {
                if before != self.sample(db, job)? {
                    return Err("identity_changed");
                }
                return Ok(before);
            }
            Action::Create(key) | Action::Replace(key) => Some(key.as_str()),
            Action::Delete => None,
        };
        if before.identity != job.expected {
            return Err("identity_changed");
        }
        // No OS compare-and-swap exists. Hold the transition only from the
        // commitment point through the mutation, then verify without it.
        let transition = gate.transition().map_err(|_| "busy")?;
        if transition.serial() != job.serial {
            return Err("busy");
        }
        let mut state = self.polish.state.lock().unwrap();
        state.check(job)?;
        state.operation.as_mut().unwrap().phase = "committing";
        let event = state.changed();
        drop(state);
        self.polish.publish(event);
        let service = dedicated_service();
        let account = job.provider.account();
        let result = match key {
            Some(key) => self.store.write_item(service, account, key),
            None => self.store.delete_item(service, account),
        };
        drop(transition);
        result.map_err(|_| "io_failed")?;
        let mut state = self.polish.state.lock().unwrap();
        state.check(job)?;
        state.operation.as_mut().unwrap().phase = "verifying";
        let event = state.changed();
        drop(state);
        self.polish.publish(event);
        let after = self.sample(db, job)?;
        if after.identity != key.map(fingerprint) {
            return Err("io_failed");
        }
        Ok(after)
    }

    pub fn run_polish(&self, db: &EchoStorage, gate: &Supervisor, job: Job) -> Result<Snapshot> {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.work(db, gate, &job)))
                .unwrap_or(Err("io_failed"));
        let transition = gate.transition().ok();
        let current = transition
            .as_ref()
            .is_some_and(|t| t.serial() == job.serial);
        let mut state = self.polish.state.lock().unwrap();
        if state.closed {
            return Err("closed");
        }
        let result = state
            .check(&job)
            .and(if current { result } else { Err("busy") });
        let row = &mut state.records[job.index];
        match result {
            Ok(observation) => row.set(observation, matches!(job.action, Action::Inspect)),
            Err("io_failed") => row.set(Observation::absent(Presence::Unavailable), false),
            Err(_) => {} // Admission already revoked the previous generation.
        }
        state.operation = None;
        state.error = result.err();
        let event = state.changed();
        drop(state);
        drop(transition);
        drop(job);
        self.polish.publish(event.clone());
        Ok(event)
    }
}
#[cfg(test)]
pub(crate) fn fixture_saved(
    service: &CredentialService,
    db: &EchoStorage,
    gate: &Supervisor,
    provider: Provider,
    source: Source,
) -> String {
    let generation = || {
        service
            .polish
            .snapshot()
            .unwrap()
            .entries
            .into_iter()
            .find(|e| e.provider == provider && e.source == source)
            .unwrap()
            .generation
    };
    if source == Source::Transcription {
        service
            .save(db, provider.speech().unwrap(), "fixture-speech", |_| {})
            .unwrap();
    }
    let run = |action| {
        let job = service
            .polish
            .begin(gate, provider, source, &generation(), action)
            .unwrap();
        assert_eq!(service.run_polish(db, gate, job).unwrap().error_code, None);
    };
    run(Action::Inspect);
    if source == Source::Dedicated {
        run(Action::Create("fixture-dedicated".into()));
    }
    generation()
}

#[cfg(test)]
mod tests {
    use super::super::{tests::CountingStore, CredentialService, CredentialStore};
    use super::*;
    use crate::storage::test_support::initialized;
    use Action::*;
    use Provider::*;
    use Source::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        store: CountingStore,
        service: CredentialService,
        db: EchoStorage,
        gate: Supervisor,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = CountingStore::default();
            Self {
                db: initialized(&dir.path().join("settings.sqlite3")),
                service: CredentialService::new(store.clone()),
                store,
                gate: Supervisor::default(),
                _dir: dir,
            }
        }
        fn entry(&self, provider: Provider, source: Source) -> Entry {
            self.service
                .polish
                .snapshot()
                .unwrap()
                .entries
                .into_iter()
                .find(|e| e.provider == provider && e.source == source)
                .unwrap()
        }
        fn begin(&self, entry: &Entry, action: Action) -> Result<Job> {
            self.service.polish.begin(
                &self.gate,
                entry.provider,
                entry.source,
                &entry.generation,
                action,
            )
        }
        fn run(&self, job: Job) -> Snapshot {
            self.service.run_polish(&self.db, &self.gate, job).unwrap()
        }
        fn inspect(&self, provider: Provider, source: Source) -> Entry {
            let entry = self.entry(provider, source);
            self.run(self.begin(&entry, Inspect).unwrap());
            self.entry(provider, source)
        }
    }

    #[test]
    fn dedicated_mutations_consume_inspection_and_never_touch_speech() {
        let mut f = Fixture::new();
        let settings = f.db.read_settings().unwrap();
        for (provider, account) in [
            (Groq, "polish-groq"),
            (Anthropic, "polish-anthropic"),
            (Mistral, "polish-mistral"),
        ] {
            let original = f.entry(provider, Dedicated);
            assert!(f.begin(&original, Create("synthetic".into())).is_err());
            let absent = f.inspect(provider, Dedicated);
            assert_eq!(absent.presence, Presence::Missing);
            assert!(f.begin(&absent, Delete).is_err());
            f.run(f.begin(&absent, Create("synthetic".into())).unwrap());
            assert!(f.begin(&absent, Create("synthetic".into())).is_err());
            assert!(f.begin(&f.entry(provider, Dedicated), Delete).is_err());
            let address = ("app.echostt.desktop.polish".into(), account.into());
            assert!(f.store.0.lock().unwrap().values.contains_key(&address));
            f.service = CredentialService::new(f.store.clone());
            assert_eq!(f.entry(provider, Dedicated).presence, Presence::Unknown);
            let saved = f.inspect(provider, Dedicated);
            assert_eq!(saved.presence, Presence::Saved);
            assert!(f.begin(&saved, Create("synthetic".into())).is_err());
            f.run(f.begin(&saved, Replace("replacement".into())).unwrap());
            assert!(f.store.0.lock().unwrap().values[&address] == "replacement");
            f.run(f.begin(&f.inspect(provider, Dedicated), Delete).unwrap());
            assert_eq!(f.entry(provider, Dedicated).presence, Presence::Missing);
            assert!(f.store.0.lock().unwrap().values.is_empty());
        }
        assert_eq!(f.db.read_settings().unwrap(), settings);
    }

    #[test]
    fn explicit_reuse_requires_speech_metadata_and_tracks_rotation_and_loss() {
        let f = Fixture::new();
        for (provider, id) in [
            (Groq, ProviderId::GroqWhisperTurbo),
            (Mistral, ProviderId::MistralVoxtral3),
        ] {
            f.store.write(service_name(), id, "synthetic").unwrap();
            f.store.reset_calls();
            assert_eq!(
                f.inspect(provider, Transcription).presence,
                Presence::Missing
            );
            assert!(f.store.calls().is_empty());
            f.service.save(&f.db, id, "synthetic", |_| {}).unwrap();
            let before = f.db.read_settings().unwrap();
            f.store.reset_calls();
            let saved = f.inspect(provider, Transcription);
            assert_eq!(saved.presence, Presence::Saved);
            assert_eq!(f.store.calls(), ["construct", "read", "construct", "read"]);
            assert!(f.begin(&saved, Delete).is_err());
            f.run(
                f.begin(&f.inspect(provider, Dedicated), Create("dedicated".into()))
                    .unwrap(),
            );
            assert_eq!(f.db.read_settings().unwrap(), before);
            assert!(f.service.resolve(&f.db, id, |_| unreachable!()).unwrap() == "synthetic");
            assert_eq!(
                f.entry(provider, Transcription).generation,
                saved.generation
            );
            f.service
                .save(&f.db, id, "rotated", |_| unreachable!())
                .unwrap();
            assert_ne!(
                f.entry(provider, Transcription).generation,
                saved.generation
            );
            let rotated = f.inspect(provider, Transcription);
            f.store.write(service_name(), id, "external").unwrap();
            f.service.resolve(&f.db, id, |_| unreachable!()).unwrap();
            assert_ne!(
                f.entry(provider, Transcription).generation,
                rotated.generation
            );
            f.inspect(provider, Transcription);
            f.store.delete(service_name(), id).unwrap();
            assert_eq!(
                f.inspect(provider, Transcription).presence,
                Presence::Missing
            );
            assert_eq!(f.db.read_settings().unwrap(), before);
            f.service.remove(&f.db, id, |_| {}).unwrap();
            assert_eq!(f.entry(provider, Dedicated).presence, Presence::Saved);
        }
    }
    #[test]
    fn speech_resolution_revokes_reuse_on_missing_or_unreadable_items() {
        for denied in [false, true] {
            let f = Fixture::new();
            let id = ProviderId::GroqWhisperTurbo;
            f.service.save(&f.db, id, "synthetic", |_| {}).unwrap();
            let saved = f.inspect(Groq, Transcription);
            assert_eq!(saved.presence, Presence::Saved);
            if denied {
                f.store.deny_reads(true);
            } else {
                f.store.delete(service_name(), id).unwrap();
            }
            assert!(f.service.resolve(&f.db, id, |_| {}).is_err());
            let revoked = f.entry(Groq, Transcription);
            assert_ne!(revoked.generation, saved.generation);
            assert_eq!(revoked.presence, Presence::Unknown);
        }
    }

    #[test]
    fn stale_authentication_failure_cannot_revoke_a_new_grant_on_the_same_row() {
        use crate::services::polish::{Action as Intent, HostedModel};
        let f = Fixture::new();
        let manager = Polish::new(f._dir.path().into(), Arc::default(), |_| {});
        f.service.polish.bind(&manager);
        let observed = f.inspect(Groq, Dedicated);
        f.run(f.begin(&observed, Create("synthetic".into())).unwrap());
        let saved = f.entry(Groq, Dedicated);
        let status = || manager.request(Intent::Read, "").unwrap();
        let activate = || {
            manager
                .use_hosted(
                    &f.service,
                    HostedModel::Qwen,
                    Dedicated,
                    &status().generation,
                    saved.generation.clone(),
                )
                .unwrap()
        };
        let first = serde_json::json!(activate());
        let old = Grant {
            model_id: HostedModel::Qwen,
            provider: Groq,
            source: Dedicated,
            credential_generation: saved.generation.clone(),
            grant_id: first["hosted"]["grantId"].as_str().unwrap().into(),
            active: true,
        };
        let next = serde_json::json!(activate());
        assert_ne!(first["hosted"]["grantId"], next["hosted"]["grantId"]);
        f.service.polish.reject(&old, Presence::Invalid);
        assert_eq!(serde_json::json!(status()), next);
        assert_eq!(f.entry(Groq, Dedicated).generation, saved.generation);
        let unrelated = f.service.polish.speech_change(ProviderId::GroqWhisperTurbo);
        assert!(manager.ready().is_some());
        drop(unrelated);
        let job = f.begin(&saved, Inspect).unwrap();
        assert!(manager.ready().is_none());
        assert!(serde_json::json!(status())["hosted"].is_null());
        f.run(job);
        let inspected = f.entry(Groq, Dedicated);
        manager
            .use_hosted(
                &f.service,
                HostedModel::Gpt,
                Dedicated,
                &status().generation,
                inspected.generation.clone(),
            )
            .unwrap();
        let replacement = f.begin(&inspected, Replace("synthetic".into())).unwrap();
        assert!(manager.ready().is_none());
        f.run(replacement);
        assert!(manager.ready().is_none());
        assert_ne!(f.entry(Groq, Dedicated).generation, inspected.generation);
    }

    #[test]
    fn invalid_external_and_unverified_items_never_authorize_a_blind_write() {
        let f = Fixture::new();
        let address = (
            "app.echostt.desktop.polish".into(),
            "polish-anthropic".into(),
        );
        let set = |key: &str| {
            f.store
                .0
                .lock()
                .unwrap()
                .values
                .insert(address.clone(), key.into());
        };
        set(" ");
        let invalid = f.inspect(Anthropic, Dedicated);
        assert_eq!(invalid.presence, Presence::Invalid);
        set("outside");
        let changed = f.run(f.begin(&invalid, Delete).unwrap());
        assert_eq!(changed.error_code, Some("identity_changed"));
        assert!(f.store.0.lock().unwrap().values[&address] == "outside");
        let store = f.store.clone();
        let target = address.clone();
        f.store.0.lock().unwrap().after_read = Some(Box::new(move || {
            store
                .0
                .lock()
                .unwrap()
                .values
                .insert(target, "another".into());
        }));
        let unstable = f.run(f.begin(&f.entry(Anthropic, Dedicated), Inspect).unwrap());
        assert_eq!(unstable.error_code, Some("identity_changed"));
        assert_eq!(f.entry(Anthropic, Dedicated).presence, Presence::Unknown);
        let current = f.inspect(Anthropic, Dedicated);
        f.store.0.lock().unwrap().lose_write = true;
        let failed = f.run(f.begin(&current, Replace("replacement".into())).unwrap());
        assert_eq!(failed.error_code, Some("io_failed"));
        assert_eq!(
            f.entry(Anthropic, Dedicated).presence,
            Presence::Unavailable
        );
        assert!(f.begin(&current, Delete).is_err());
        f.store.0.lock().unwrap().fail_delete = true;
        let failed = f.run(f.begin(&f.inspect(Anthropic, Dedicated), Delete).unwrap());
        assert_eq!(failed.error_code, Some("io_failed"));
        assert!(f.begin(&f.entry(Anthropic, Dedicated), Delete).is_err());
    }

    // Hold only the fake backend. The real authority and admission gate must stay responsive.
    fn pause(
        store: &CountingStore,
        writing: bool,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, wait) = std::sync::mpsc::channel();
        let (release, paused) = std::sync::mpsc::channel();
        let hook = Box::new(move || {
            entered.send(()).unwrap();
            paused
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
        let mut state = store.0.lock().unwrap();
        if writing {
            state.before_write = Some(hook)
        } else {
            state.after_read = Some(hook)
        }
        (wait, release)
    }

    #[test]
    fn setup_capture_reentry_cancellation_and_close_fence_late_work() {
        for case in ["capture", "cancel", "close", "commit", "verify"] {
            let f = Fixture::new();
            let entry = f.inspect(Groq, Dedicated);
            let setup = f.gate.reserve_polish_setup().unwrap();
            assert_eq!(f.begin(&entry, Inspect).err(), Some("busy"));
            drop(setup);
            let capture = f.gate.admit(None).unwrap();
            assert_eq!(f.begin(&entry, Inspect).err(), Some("busy"));
            drop(capture);
            let action = if case == "close" {
                Inspect
            } else {
                Create("synthetic".into())
            };
            let job = f.begin(&entry, action).unwrap();
            let id = job.id.clone();
            let (wait, release) = pause(&f.store, matches!(case, "commit" | "verify"));
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| f.service.run_polish(&f.db, &f.gate, job));
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                let authority = &f.service.polish;
                let op = authority.snapshot().unwrap().operation.unwrap();
                assert_eq!(op.operation_id, id);
                assert!(f.gate.reserve_polish_setup().is_err());
                assert_eq!(authority.cancel(&uuid()).err(), Some("stale_generation"));
                match case {
                    "capture" => drop(f.gate.admit(None).unwrap()),
                    "cancel" => {
                        assert_eq!(
                            authority.cancel(&id).unwrap().operation.unwrap().phase,
                            "cancelling"
                        );
                        assert!(f.gate.reserve_polish_setup().is_err());
                    }
                    "close" => authority.close(),
                    "commit" | "verify" => {
                        assert_eq!(op.phase, "committing");
                        assert_eq!(authority.cancel(&id).err(), Some("committed"));
                        assert!(f.gate.admit(None).is_err());
                    }
                    _ => unreachable!(),
                }
                if case == "verify" {
                    let (reading, resume) = pause(&f.store, false);
                    release.send(()).unwrap();
                    reading
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    assert_eq!(authority.cancel(&id).err(), Some("committed"));
                    drop(f.gate.admit(None).unwrap());
                    resume.send(()).unwrap();
                } else {
                    release.send(()).unwrap()
                }
                let result = worker.join().unwrap();
                if case == "close" {
                    assert_eq!(result.err(), Some("closed"));
                    assert_eq!(authority.snapshot().err(), Some("closed"));
                    return;
                }
                let done = result.unwrap();
                assert!(done.operation.is_none());
                assert_eq!(
                    done.error_code,
                    match case {
                        "commit" => None,
                        "cancel" => Some("cancelled"),
                        _ => Some("busy"),
                    }
                );
                assert_eq!(
                    f.store.calls().contains(&"write"),
                    matches!(case, "commit" | "verify")
                );
                assert_eq!(
                    f.entry(Groq, Dedicated).presence,
                    if case == "commit" {
                        Presence::Saved
                    } else {
                        Presence::Unknown
                    }
                );
                assert_eq!(f.gate.epoch(), 0);
                assert!(f.gate.reserve_polish_setup().is_ok());
            });
        }
    }

    #[test]
    fn speech_writers_revoke_even_when_metadata_fails_or_inspection_is_in_flight() {
        let f = Fixture::new();
        let id = ProviderId::GroqWhisperTurbo;
        f.service.save(&f.db, id, "synthetic", |_| {}).unwrap();
        let prior = f.inspect(Groq, Transcription);
        let (wait, release) = pause(&f.store, true);
        std::thread::scope(|scope| {
            let worker =
                scope.spawn(|| f.service.save(&f.db, id, "replacement", |_| unreachable!()));
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let row = f.entry(Groq, Transcription);
            assert_ne!(prior.generation, row.generation);
            assert_eq!(f.begin(&row, Inspect).err(), Some("busy"));
            release.send(()).unwrap();
            worker.join().unwrap().unwrap();
        });
        let (wait, release) = pause(&f.store, false);
        let job = f.begin(&f.entry(Groq, Transcription), Inspect).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| f.run(job));
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let change = f.service.polish.speech_change(id);
            f.db.update_settings(
                f.db.read_settings().unwrap().revision,
                crate::storage::SettingsPatch {
                    provider_key_statuses: Some(
                        [(id.as_str().into(), "invalid".into())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            )
            .unwrap();
            drop(change);
            release.send(()).unwrap();
            assert_eq!(worker.join().unwrap().error_code, Some("stale_generation"));
        });
        f.store.reset_calls();
        let invalid = f.inspect(Groq, Transcription);
        assert_eq!(invalid.presence, Presence::Invalid);
        assert!(f.store.calls().is_empty());
        rusqlite::Connection::open(f._dir.path().join("settings.sqlite3")).unwrap()
            .execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'fixture'); END;").unwrap();
        assert!(f.service.remove(&f.db, id, |_| unreachable!()).is_err());
        assert_ne!(f.entry(Groq, Transcription).generation, invalid.generation);
        assert_eq!(f.entry(Groq, Transcription).presence, Presence::Unknown);
    }
}
