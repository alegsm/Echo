//! In-memory observations only. No Polish setup operation grants permission to send text.
use super::{
    delete_confirmed, service_name, validate_api_key, CredentialService, CredentialStore,
    DeleteOutcome,
};
use crate::providers::keys::{GroqSlot, KeyAddress, KeyProvider};
#[cfg(test)]
use crate::providers::ProviderId;
use crate::services::local_engine::Supervisor;
use crate::services::polish::{Grant, Polish, WeakPolish};
use crate::storage::{EchoStorage, KeyRecord, KeyStatus, SettingsUpdate};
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
}
impl Provider {
    // The dashboard selects a provider, never an arbitrary model or account.
    // GPT-OSS uses Groq and Haiku uses Anthropic.
    const fn item(self) -> KeyAddress {
        match self {
            Self::Groq => KeyProvider::Groq.address(Some(GroqSlot::Legacy)),
            Self::Anthropic => KeyProvider::Anthropic.address(None),
        }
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
    entries: [Entry; 3],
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
    /// The item that was read, if any was.
    address: Option<KeyAddress>,
    identity: Option<[u8; 32]>,
}

impl Observation {
    fn absent(presence: Presence) -> Self {
        Self {
            presence,
            address: None,
            identity: None,
        }
    }
}

/// One saved key as Echo last used it. The epoch changes when Echo writes or removes the key,
/// cannot read it, finds another one in its place, or learns that the provider refused it. An
/// earlier reference then proves nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyRef {
    address: KeyAddress,
    epoch: u64,
}

impl KeyRef {
    pub(super) const fn address(self) -> KeyAddress {
        self.address
    }
}

/// The key that the saved status of an item is about.
#[derive(Clone, Copy, Default)]
enum Described {
    /// Echo has read no key there since it started, so it takes the saved status as it is.
    #[default]
    Unread,
    Key([u8; 32]),
    /// A write, a deletion or a loss came between, and no new status has been saved yet.
    Unknown,
}

impl Described {
    /// Whether the saved status is about another key than the one found now.
    fn differs(self, found: [u8; 32]) -> bool {
        match self {
            Self::Unread => false,
            Self::Key(described) => described != found,
            Self::Unknown => true,
        }
    }
}

#[derive(Default)]
struct Item {
    epoch: u64,
    described: Described,
}

/// The item an inspection found, and the key it found there.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SavedKey {
    address: KeyAddress,
    identity: [u8; 32],
}

struct Record {
    entry: Entry,
    /// The item this row describes. A row for the transcription key has none until an
    /// inspection finds which item is selected.
    address: Option<KeyAddress>,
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
            address: (source == Source::Dedicated).then_some(provider.item()),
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
        if self.entry.source == Source::Transcription {
            self.address = observation.address;
        }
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
    records: [Record; 3],
    items: [Item; KeyAddress::ALL.len()],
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
            items: Default::default(),
            operation: None,
            error: None,
            closed: false,
            records: [
                Record::new(Groq, Dedicated),
                Record::new(Groq, Transcription),
                Record::new(Anthropic, Dedicated),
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
    fn key(&self, address: KeyAddress) -> KeyRef {
        KeyRef {
            address,
            epoch: self.items[address as usize].epoch,
        }
    }
    /// Ends every reference to the key at `address`. What the saved status is about stays known,
    /// so a key found later is still compared with it.
    fn renew(&mut self, address: KeyAddress) {
        self.items[address as usize].epoch += 1;
    }
    /// The item may hold another key from now on. The next key found there is not trusted with
    /// the saved status, unless Echo knows that the status is about that very key.
    fn doubt(&mut self, address: KeyAddress) {
        let described = &mut self.items[address as usize].described;
        if matches!(described, Described::Unread) {
            *described = Described::Unknown;
        }
    }
    /// Rows that describe `address`. A transcription row without an item may be about to
    /// describe either Groq item, so any Groq address includes it.
    fn rows(&self, address: KeyAddress) -> Vec<usize> {
        let groq = matches!(address, KeyAddress::GroqSpeech | KeyAddress::GroqLegacy);
        let describes = |row: &Record| match row.address {
            Some(described) => described == address,
            None => groq,
        };
        (0..self.records.len())
            .filter(|index| describes(&self.records[*index]))
            .collect()
    }
    /// Rows besides `index` that an inspection tied to the item at `address`.
    fn others(&self, address: KeyAddress, index: usize) -> Vec<usize> {
        (0..self.records.len())
            .filter(|row| *row != index && self.records[*row].address == Some(address))
            .collect()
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

/// Keeps the affected rows closed to new inspections until the change of the key has committed.
/// Its event goes out when it is dropped, after the settings it depends on.
pub(crate) struct KeyChange<'a> {
    authority: &'a Authority,
    notify: Vec<Publication>,
    rows: Vec<usize>,
}
impl Drop for KeyChange<'_> {
    fn drop(&mut self) {
        let mut state = self.authority.state.lock().unwrap();
        let mut idle = false;
        for index in &self.rows {
            let row = &mut state.records[*index];
            row.writers -= 1;
            idle |= row.writers == 0;
        }
        let event = (idle && !state.closed).then(|| state.changed());
        drop(state);
        if let Some(event) = event {
            self.authority.publish(event);
        }
        for notify in self.notify.drain(..) {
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
        check: impl FnOnce(Polish, SavedKey) -> Result<T>,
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
        let saved = row
            .address
            .zip(row.identity)
            .map(|(address, identity)| SavedKey { address, identity })
            .ok_or("stale_generation")?;
        check(self.manager().ok_or("closed")?, saved)
    }

    /// Ends one correction permission. A provider that refuses a correction says nothing about
    /// transcription, so other uses of the same key continue.
    fn reject(&self, grant: &Grant, reason: Presence) {
        self.end(grant, reason, None);
    }

    /// `lost` is the key an item was read for and no longer gave. Every use of that key ends,
    /// even when this permission has already ended, unless the key had changed since the read
    /// began. The new reference stands for what the item holds now.
    fn end(&self, grant: &Grant, reason: Presence, lost: Option<KeyRef>) -> Option<KeyRef> {
        let mut state = self.state.lock().unwrap();
        let lost = lost.filter(|key| !state.closed && state.key(key.address) == *key);
        let index = state.index(grant.provider, grant.source).ok()?;
        let own = state.records[index].entry.generation == grant.credential_generation;
        let notify = self.manager().filter(|_| own).and_then(|manager| {
            let only = lost.is_none().then_some(grant);
            manager.invalidate(&grant.credential_generation, only)
        });
        let mut event = None;
        if own && (lost.is_some() || notify.is_some()) {
            state.records[index].set(Observation::absent(reason), false);
            event = Some(state.changed());
        }
        let change = lost.map(|KeyRef { address, .. }| {
            state.renew(address);
            if reason != Presence::Unavailable {
                state.doubt(address);
            }
            let mut rows = state.others(address, index);
            // Inspected again since, and that inspection found the key that is gone now.
            let row = &state.records[index];
            if row.address == Some(address) && row.identity.is_some() {
                rows.push(index);
            }
            (state.key(address), self.begin_change(&mut state, rows))
        });
        drop(state);
        if let Some(notify) = notify {
            notify();
        }
        if let Some(event) = event {
            self.publish(event);
        }
        change.map(|(key, _)| key)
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
    /// The key at `address` is about to change or can no longer be read. Every permission and
    /// reference taken from it ends now, whatever happens next. The authority lock is never held
    /// across the OS call or the settings commit that follows.
    pub fn change(&self, address: KeyAddress) -> KeyChange<'_> {
        let mut state = self.state.lock().unwrap();
        state.renew(address);
        let rows = state.rows(address);
        self.begin_change(&mut state, rows)
    }
    fn begin_change(
        &self,
        state: &mut State,
        rows: impl IntoIterator<Item = usize>,
    ) -> KeyChange<'_> {
        let mut change = KeyChange {
            authority: self,
            notify: Vec::new(),
            rows: rows.into_iter().collect(),
        };
        let mut closed = false;
        for index in &change.rows {
            let row = &mut state.records[*index];
            if row.writers == 0 {
                change.notify.extend(self.invalidate(row));
                row.revoke();
                closed = true;
            }
            row.writers += 1;
        }
        state.sequence += u64::from(closed);
        change
    }
    /// The reference to whatever `address` holds now.
    fn current(&self, address: KeyAddress) -> KeyRef {
        self.state.lock().unwrap().key(address)
    }
    /// Call before anything that may leave another key at `address`, and before saving a status
    /// for it. Only `settle` takes the doubt away, so a failure in between is not forgotten.
    pub(super) fn doubt(&self, address: KeyAddress) -> KeyRef {
        let mut state = self.state.lock().unwrap();
        state.doubt(address);
        state.key(address)
    }
    /// The saved status now fits what `address` holds: `found`, or any key when that is not
    /// known, because "unchecked" is true of every key. Does nothing if the key changed since.
    pub(super) fn settle(&self, key: KeyRef, found: Option<[u8; 32]>) {
        let mut state = self.state.lock().unwrap();
        if state.key(key.address) == key {
            state.items[key.address as usize].described =
                found.map_or(Described::Unread, Described::Key);
        }
    }
    /// Notes that `address` holds `key`, and returns the reference its results must carry.
    /// The second value is true when the saved status is about another key. The caller must then
    /// save "unchecked". Rows that describe another key, or that are being inspected right now,
    /// close.
    pub(super) fn observe_key(
        &self,
        address: KeyAddress,
        key: &str,
    ) -> (KeyRef, bool, KeyChange<'_>) {
        let found = fingerprint(key);
        let identity = Some(found);
        let mut state = self.state.lock().unwrap();
        let described = state.items[address as usize].described;
        let mut rows = state.rows(address);
        let differs = |known: Option<[u8; 32]>| known.is_some() && known != identity;
        let rotated = described.differs(found)
            || rows.iter().any(|row| differs(state.records[*row].identity));
        let inspecting = state
            .operation
            .as_ref()
            .and_then(|op| state.index(op.provider, op.source).ok());
        rows.retain(|index| {
            let row = &state.records[*index];
            inspecting == Some(*index)
                || differs(row.identity)
                || (row.inspected && row.identity != identity)
        });
        if rotated {
            state.renew(address);
        } else {
            state.items[address as usize].described = Described::Key(found);
        }
        let change = self.begin_change(&mut state, rows);
        (state.key(address), rotated, change)
    }
    /// What an inspection found at `address`. Anything but the key Echo last saw there ends
    /// every other use of that key. The inspected row reports the result itself. The first value
    /// is true when the saved status is about another key and the caller must save "unchecked".
    fn inspected(
        &self,
        address: KeyAddress,
        identity: Option<[u8; 32]>,
        index: usize,
    ) -> (bool, KeyChange<'_>) {
        let mut state = self.state.lock().unwrap();
        let mut rows = state.others(address, index);
        rows.retain(|row| {
            let known = state.records[*row].identity;
            known.is_some() && known != identity
        });
        let described = state.items[address as usize].described;
        let changed = identity.is_some_and(|found| described.differs(found));
        if identity.is_none() || !rows.is_empty() || changed {
            state.renew(address);
        }
        if let Some(found) = identity.filter(|_| !changed) {
            state.items[address as usize].described = Described::Key(found);
        }
        (changed, self.begin_change(&mut state, rows))
    }
    /// Whether nothing has changed or refused the key since `key` was taken.
    pub fn is_current(&self, key: KeyRef) -> bool {
        let state = self.state.lock().unwrap();
        !state.closed && state.key(key.address) == key
    }
    /// The provider refused the key. Unless the key has already changed, every permission taken
    /// from it ends, and the new reference admits the "invalid" status. The rows stay closed
    /// until the returned change is dropped.
    fn refuse(&self, key: KeyRef) -> Option<(KeyRef, KeyChange<'_>)> {
        let mut state = self.state.lock().unwrap();
        if state.closed || state.key(key.address) != key {
            return None;
        }
        state.renew(key.address);
        let rows = state.rows(key.address);
        let change = self.begin_change(&mut state, rows);
        Some((state.key(key.address), change))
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
            && (provider != Provider::Groq || !matches!(action, Action::Inspect))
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

/// The service that holds the item. AI Correction keys have one of their own.
pub(super) fn service_of(address: KeyAddress) -> &'static str {
    static CORRECTION: OnceLock<String> = OnceLock::new();
    if address.is_correction_item() {
        CORRECTION.get_or_init(|| format!("{}.polish", service_name()))
    } else {
        service_name()
    }
}

pub(super) fn fingerprint(key: &str) -> [u8; 32] {
    static SALT: OnceLock<Uuid> = OnceLock::new();
    Sha256::new()
        .chain_update(SALT.get_or_init(Uuid::new_v4).as_bytes())
        .chain_update((key.len() as u64).to_be_bytes())
        .chain_update(key.as_bytes())
        .finalize()
        .into()
}

/// A key read for one job. It never leaves native code, and nothing prints it.
pub(crate) struct ResolvedKey {
    pub(super) key: String,
    pub(super) reference: KeyRef,
    pub(super) authority: Arc<Authority>,
}

impl ResolvedKey {
    pub(crate) fn as_str(&self) -> &str {
        &self.key
    }
    pub(crate) fn reference(&self) -> KeyRef {
        self.reference
    }
    /// Whether this is still the saved key, as far as Echo knows. A request may leave only then.
    pub(crate) fn is_current(&self) -> bool {
        self.authority.is_current(self.reference)
    }
    /// The provider refused this key. Permission to correct with it ends before `record` runs,
    /// and `record` receives the reference that admits the "invalid" status. A late refusal of
    /// a key that has since changed does nothing and answers false.
    pub(crate) fn refuse(&self, record: impl FnOnce(KeyRef)) -> bool {
        let refused = self.authority.refuse(self.reference);
        if let Some((reference, _)) = &refused {
            record(*reference);
        }
        refused.is_some()
    }
}

#[cfg(test)]
impl From<&str> for ResolvedKey {
    fn from(key: &str) -> Self {
        let authority = Arc::<Authority>::default();
        let reference = authority.state.lock().unwrap().key(KeyAddress::GroqSpeech);
        Self {
            key: key.into(),
            reference,
            authority,
        }
    }
}
#[cfg(test)]
impl std::fmt::Debug for ResolvedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResolvedKey(<redacted>)")
    }
}
#[cfg(test)]
impl PartialEq for ResolvedKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
#[cfg(test)]
impl PartialEq<&str> for ResolvedKey {
    fn eq(&self, other: &&str) -> bool {
        self.key == *other
    }
}

/// The saved-key metadata a correction checks before it reads a key, and corrects when it finds
/// another one.
pub(crate) trait KeyMetadata: Send + Sync {
    fn storage(&self) -> &EchoStorage;
    fn publish(&self, update: &SettingsUpdate);
}
pub(crate) type Markers = Arc<dyn KeyMetadata>;

#[cfg(test)]
impl KeyMetadata for EchoStorage {
    fn storage(&self) -> &EchoStorage {
        self
    }
    fn publish(&self, _: &SettingsUpdate) {}
}

/// The item a correction choice may use now, from saved metadata alone. The transcription key
/// is the selected Groq item. AI Correction's own Groq item stays usable until a saved choice
/// names the speech item for both features.
pub(crate) fn check_markers(
    db: &EchoStorage,
    (provider, source): (Provider, Source),
) -> std::result::Result<KeyAddress, Presence> {
    let settings = db
        .read_settings()
        .map_err(|_| Presence::Unavailable)?
        .settings;
    let account = KeyAddress::GroqSpeech.account();
    let refused = settings
        .provider_key_statuses
        .get(account)
        .is_some_and(|status| status == KeyStatus::Invalid.as_str());
    match (provider, source, settings.groq_slot) {
        (Provider::Anthropic, Source::Dedicated, _) => Ok(provider.item()),
        (Provider::Anthropic, Source::Transcription, _) => Err(Presence::Invalid),
        (Provider::Groq, Source::Dedicated, None) => Ok(provider.item()),
        (Provider::Groq, Source::Dedicated, Some(GroqSlot::Speech)) => Err(Presence::Unknown),
        (Provider::Groq, Source::Transcription, _)
            if settings.provider_key_saved.get(account) != Some(&true) =>
        {
            Err(Presence::Missing)
        }
        (Provider::Groq, ..) if refused => Err(Presence::Invalid),
        (Provider::Groq, ..) => Ok(KeyProvider::Groq.address(settings.groq_slot)),
    }
}

#[derive(Clone)]
pub(crate) struct Reader {
    authority: Arc<Authority>,
    store: Arc<dyn CredentialStore + Send + Sync>,
    saved: SavedKey,
}

impl Reader {
    pub fn allows(
        &self,
        grant: &Grant,
        ready: &crate::services::polish::Ready,
        deadline: tokio::time::Instant,
    ) -> bool {
        self.authority
            .with_saved(grant, |manager, saved| {
                Ok(saved == self.saved && manager.allows(grant, ready, deadline))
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
        let address = match (&markers, grant.source) {
            (Some(saved), source) => check_markers(saved.storage(), (grant.provider, source))?,
            (None, Source::Dedicated) => grant.provider.item(),
            (None, Source::Transcription) => return Err(Presence::Unavailable),
        };
        // Another item was selected since the user allowed this one.
        if address != self.saved.address {
            return Err(Presence::Unknown);
        }
        // Release the job's storage accessor before a potentially stalled OS prompt.
        let markers = markers.map(|markers| Arc::downgrade(&markers));
        let expected = self.authority.current(address);
        if !live() {
            return Err(Presence::Unknown);
        }
        let item = self.store.read_item(service_of(address), address.account());
        let found = item
            .as_ref()
            .ok()
            .and_then(|key| key.as_deref().map(fingerprint));
        let reason = match item {
            Err(_) => Presence::Unavailable,
            Ok(None) => Presence::Missing,
            Ok(Some(key)) if found == Some(self.saved.identity) => {
                return validate_api_key(&key)
                    .map(str::to_owned)
                    .map_err(|_| Presence::Invalid)
            }
            Ok(Some(_)) => Presence::Unknown,
        };
        // This holds even when the dictation has stopped waiting for a stalled prompt.
        let key = self.authority.end(grant, reason, Some(expected));
        // Another program replaced the key. Without the accessor, or when the commit fails, the
        // next read of the key saves this instead.
        let markers = markers.and_then(|markers| markers.upgrade());
        if let (Some(key), Some(_), Some(markers)) = (key, found, markers) {
            let unchecked = KeyRecord::checked(KeyStatus::Unchecked);
            let admitted = || self.authority.is_current(key);
            if let Ok(update) = markers.storage().record_key(address, unchecked, admitted) {
                self.authority.settle(key, found);
                if let Some(update) = update {
                    markers.publish(&update);
                }
            }
        }
        Err(reason)
    }
}

impl CredentialService {
    pub fn reader(&self, saved: SavedKey) -> Reader {
        Reader {
            authority: self.polish.clone(),
            store: self.store.clone(),
            saved,
        }
    }
    fn observe_item(&self, address: KeyAddress) -> Result<Observation> {
        let item = self.store.read_item(service_of(address), address.account());
        let item = item.map_err(|_| "io_failed")?;
        Ok(Observation {
            presence: match item.as_deref().map(validate_api_key) {
                None => Presence::Missing,
                Some(Ok(_)) => Presence::Saved,
                Some(Err(_)) => Presence::Invalid,
            },
            address: Some(address),
            identity: item.as_deref().map(fingerprint),
        })
    }

    /// Reads one item for `job` and closes every other use of a key that is no longer there. The
    /// caller holds the item's lock.
    fn read_for(
        &self,
        db: &EchoStorage,
        job: &Job,
        address: KeyAddress,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<Observation> {
        let found = self.observe_item(address);
        let identity = found.as_ref().ok().and_then(|found| found.identity);
        let (changed, _change) = self.polish.inspected(address, identity, job.index);
        let found = found?;
        if identity.is_none() {
            self.polish.doubt(address);
        }
        if changed {
            // Another program replaced the key, so the last answer was about another one.
            let unchecked = KeyRecord::checked(KeyStatus::Unchecked);
            self.record(db, address, unchecked, identity, publish)
                .map_err(|_| "io_failed")?;
        }
        Ok(found)
    }

    fn sample(
        &self,
        db: &EchoStorage,
        job: &Job,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<Observation> {
        let markers = || check_markers(db, (job.provider, job.source));
        match (job.source, markers()) {
            (_, Err(Presence::Unavailable)) => Err("io_failed"),
            (_, Ok(address)) => self.read_for(db, job, address, publish),
            (Source::Transcription, Err(presence)) => Ok(Observation::absent(presence)),
            // AI Correction's own item can still be replaced or deleted when it may not be used.
            (Source::Dedicated, Err(_)) => {
                let mut found = self.read_for(db, job, job.provider.item(), publish)?;
                // The read clears a refusal that was about another key.
                if found.presence == Presence::Saved && markers() == Err(Presence::Invalid) {
                    found.presence = Presence::Invalid;
                }
                Ok(found)
            }
        }
    }

    /// Whether the item holds what the job asked for, after the OS accepted the change.
    fn verify(
        &self,
        job: &Job,
        expected: Option<[u8; 32]>,
        deleted: Option<DeleteOutcome>,
    ) -> Result<Observation> {
        let mut state = self.polish.state.lock().unwrap();
        state.check(job)?;
        state.operation.as_mut().unwrap().phase = "verifying";
        let event = state.changed();
        drop(state);
        self.polish.publish(event);
        let after = match deleted {
            // The deletion that said so is the evidence. The key is never read to find out.
            Some(DeleteOutcome::Deleted | DeleteOutcome::NotFound) => {
                Observation::absent(Presence::Missing)
            }
            Some(DeleteOutcome::Unconfirmed) => return Err("io_failed"),
            None => self.observe_item(job.provider.item())?,
        };
        if after.identity != expected {
            return Err("io_failed");
        }
        Ok(after)
    }

    fn work(
        &self,
        db: &EchoStorage,
        gate: &Supervisor,
        job: &Job,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<Observation> {
        self.polish.state.lock().unwrap().check(job)?;
        // Declared before the lock, so its event goes out after the lock is released.
        let _change;
        let _operation = match job.source {
            Source::Dedicated => self.lock_item(job.provider.item()),
            Source::Transcription => self
                .lock_selected(db, KeyProvider::Groq, || "io_failed".into())
                .map(|locked| locked.operation),
        }
        .map_err(|_| "io_failed")?;
        let before = self.sample(db, job, publish)?;
        self.polish.state.lock().unwrap().check(job)?;
        let key = match &job.action {
            Action::Inspect => {
                if before != self.sample(db, job, publish)? {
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
        let address = job.provider.item();
        let mut state = self.polish.state.lock().unwrap();
        state.check(job)?;
        state.operation.as_mut().unwrap().phase = "committing";
        // This job's row closed when it began. Close the other uses of the same item.
        state.renew(address);
        state.doubt(address);
        let others = state.others(address, job.index);
        _change = self.polish.begin_change(&mut state, others);
        let event = state.changed();
        drop(state);
        self.polish.publish(event);
        let (service, account) = (service_of(address), address.account());
        let result = match key {
            Some(key) => self.store.write_item(service, account, key).map(|()| None),
            None => delete_confirmed(|| self.store.delete_item(service, account)).map(Some),
        };
        drop(transition);
        let deleted = result.map_err(|_| "io_failed")?;
        let expected = key.map(fingerprint);
        let after = self.verify(job, expected, deleted).inspect_err(|_| {
            if key.is_some() {
                self.record_unverified(db, address, publish);
            }
        })?;
        self.record(
            db,
            address,
            KeyRecord::item(key.is_some()),
            expected,
            publish,
        )
        .map_err(|_| "io_failed")?;
        Ok(after)
    }

    /// Runs an admitted job. `publish` receives the settings a changed key committed, before
    /// the result is announced.
    pub fn run_polish(
        &self,
        db: &EchoStorage,
        gate: &Supervisor,
        job: Job,
        publish: impl Fn(&SettingsUpdate),
    ) -> Result<Snapshot> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.work(db, gate, &job, &publish)
        }))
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
            .save(db, ProviderId::GroqWhisperTurbo, "fixture-speech", |_| {})
            .unwrap();
    }
    let run = |action| {
        let job = service
            .polish
            .begin(gate, provider, source, &generation(), action)
            .unwrap();
        assert_eq!(
            service
                .run_polish(db, gate, job, |_| {})
                .unwrap()
                .error_code,
            None
        );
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
            self.service
                .run_polish(&self.db, &self.gate, job, |_| {})
                .unwrap()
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
        for (provider, account) in [(Groq, "polish-groq"), (Anthropic, "polish-anthropic")] {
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
        let (provider, id) = (Groq, ProviderId::GroqWhisperTurbo);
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
        f.service.remove(&f.db, id.as_str(), |_| {}).unwrap();
        assert_eq!(f.entry(provider, Dedicated).presence, Presence::Saved);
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
                    HostedModel::Gpt,
                    Dedicated,
                    &status().generation,
                    saved.generation.clone(),
                )
                .unwrap()
        };
        let first = serde_json::json!(activate());
        let old = Grant {
            model_id: HostedModel::Gpt,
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
        let unrelated = f.service.polish.change(KeyAddress::GroqSpeech);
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

    // Keep: with AI Correction's Groq item selected, its editor changes the key transcription
    // uses too. The other uses end, and the shared metadata commits before the result shows.
    #[test]
    fn a_dedicated_change_of_the_selected_item_reaches_every_use_of_it() {
        use super::super::AccountStore;
        const ITEM: (&str, &str) = ("app.echostt.desktop.polish", "polish-groq");
        let f = Fixture::new();
        let id = ProviderId::GroqWhisperTurbo;
        let revision = f.db.read_settings().unwrap().revision;
        let empty = Some((false, KeyStatus::Unchecked));
        f.db.select_groq(revision, GroqSlot::Legacy, empty).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let events = log.clone();
        f.service.polish.observe(move |event| {
            let done = event.operation.is_none();
            events
                .lock()
                .unwrap()
                .push(if done { "done" } else { "progress" });
        });
        let metadata = || {
            let settings = f.db.read_settings().unwrap().settings;
            let status = settings.provider_key_statuses[id.account()].clone();
            (settings.key_saved(id), status)
        };
        let run = |entry: &Entry, action| {
            let job = f.begin(entry, action).unwrap();
            f.store.reset_calls();
            log.lock().unwrap().clear();
            let publish = |_: &SettingsUpdate| log.lock().unwrap().push("settings");
            f.service
                .run_polish(&f.db, &f.gate, job, publish)
                .unwrap()
                .error_code
        };
        let settings_before_result = || {
            let log = log.lock().unwrap();
            let settings = log.iter().position(|event| *event == "settings");
            settings.is_some_and(|at| !log[..at].contains(&"done") && log[at..].contains(&"done"))
        };

        let absent = f.inspect(Groq, Dedicated);
        assert_eq!(run(&absent, Create("synthetic-1".into())), None);
        assert_eq!(metadata(), (true, "unchecked".into()));
        assert!(settings_before_result());

        for change in ["replace", "delete"] {
            let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
            assert_eq!(f.inspect(Groq, Transcription).presence, Presence::Saved);
            assert!(key.refuse(|key| {
                f.service
                    .record_status(&f.db, key, KeyStatus::Invalid, |_| {})
                    .unwrap();
            }));
            // A refused key may not be used for correction, but its editor still works.
            let refused = f.inspect(Groq, Dedicated);
            assert_eq!(refused.presence, Presence::Invalid);
            let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
            let script = [Ok(DeleteOutcome::Unconfirmed), Ok(DeleteOutcome::NotFound)];
            let (action, calls, after) = if change == "replace" {
                let calls = vec!["read", "write", "read"];
                (Replace("synthetic-2".into()), calls, true)
            } else {
                f.store.0.lock().unwrap().deletions.extend(script);
                (Delete, vec!["read", "delete", "delete"], false)
            };
            assert_eq!(run(&refused, action), None);
            let calls: Vec<_> = calls.iter().flat_map(|call| ["construct", call]).collect();
            assert_eq!(f.store.calls(), calls);
            assert_eq!(metadata(), (after, "unchecked".into()), "{change}");
            assert!(settings_before_result(), "{change}");
            assert!(!f.service.polish.is_current(key.reference()), "{change}");
            assert_eq!(f.entry(Groq, Transcription).presence, Presence::Unknown);
        }

        // A deletion nobody confirmed keeps the marker, so the user can try again.
        f.service.save(&f.db, id, "synthetic-3", |_| {}).unwrap();
        f.store.0.lock().unwrap().unconfirmed_delete = true;
        let saved = f.inspect(Groq, Dedicated);
        assert_eq!(run(&saved, Delete), Some("io_failed"));
        assert_eq!(
            f.store.calls().iter().filter(|c| **c == "delete").count(),
            2
        );
        assert_eq!(metadata(), (true, "unchecked".into()));
        assert!(f.store.read_item(ITEM.0, ITEM.1).unwrap().is_some());
        f.store.0.lock().unwrap().unconfirmed_delete = false;
        let again = f.inspect(Groq, Dedicated);
        assert_eq!(run(&again, Delete), None);
        assert!(!metadata().0);
    }

    // Keep: an inspection or the correction editor can be the first to meet a key another
    // program saved. The saved answer belongs to the old key, so it goes before the new key is
    // offered, and the next transcription must not find it again.
    #[test]
    fn a_key_met_first_by_ai_correction_is_unchecked_for_transcription_too() {
        use super::super::AccountStore;
        let id = ProviderId::GroqWhisperTurbo;
        let mut wrong = Vec::new();
        for (source, legacy) in [
            (Transcription, false),
            (Transcription, true),
            (Dedicated, true),
        ] {
            for event in [
                "changed",
                "refused and changed",
                "lost and saved again",
                "not verified",
            ] {
                // The transcription row has no editor, and a refused key is not read for it.
                if source == Transcription
                    && matches!(event, "refused and changed" | "not verified")
                {
                    continue;
                }
                let mut f = Fixture::new();
                let (service, account) = if legacy {
                    let revision = f.db.read_settings().unwrap().revision;
                    let empty = Some((false, KeyStatus::Unchecked));
                    f.db.select_groq(revision, GroqSlot::Legacy, empty).unwrap();
                    ("app.echostt.desktop.polish", "polish-groq")
                } else {
                    (service_name(), id.account())
                };
                let status = |f: &Fixture| {
                    let settings = f.db.read_settings().unwrap().settings;
                    settings.provider_key_statuses[id.account()].clone()
                };
                let outside = |f: &Fixture, key| f.store.write_item(service, account, key).unwrap();
                f.service.save(&f.db, id, "synthetic-1", |_| {}).unwrap();
                let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
                let answer = |key, status| {
                    let recorded = f.service.record_status(&f.db, key, status, |_| {});
                    assert_eq!(recorded, Ok(true));
                };
                answer(key.reference(), KeyStatus::Valid);
                let published = std::cell::Cell::new(0);
                let mut inspected = Presence::Saved;
                match event {
                    "changed" => outside(&f, "synthetic-2"),
                    "refused and changed" => {
                        assert!(key.refuse(|key| answer(key, KeyStatus::Invalid)));
                        outside(&f, "synthetic-2");
                    }
                    "lost and saved again" => {
                        f.store.delete_item(service, account).unwrap();
                        // The inspection is the first read since Echo started.
                        f.service = CredentialService::new(f.store.clone());
                        inspected = Presence::Missing;
                    }
                    _ => {
                        let saved = f.inspect(Groq, source);
                        let denied = f.store.clone();
                        f.store.0.lock().unwrap().before_write =
                            Some(Box::new(move || denied.deny_reads(true)));
                        let failed = f.run(f.begin(&saved, Replace("synthetic-2".into())).unwrap());
                        assert_eq!(failed.error_code, Some("io_failed"));
                        f.store.deny_reads(false);
                        if status(&f) != "unchecked" {
                            wrong.push((source, legacy, event, "after the save"));
                        }
                    }
                }
                let job = f.begin(&f.entry(Groq, source), Inspect).unwrap();
                f.service
                    .run_polish(&f.db, &f.gate, job, |update| {
                        let statuses = &update.current.settings.provider_key_statuses;
                        assert_eq!(statuses[id.account()], "unchecked");
                        published.set(published.get() + 1);
                    })
                    .unwrap();
                if f.entry(Groq, source).presence != inspected {
                    wrong.push((source, legacy, event, "in the inspection"));
                }
                if event.ends_with("changed") && (status(&f) != "unchecked" || published.get() != 1)
                {
                    wrong.push((source, legacy, event, "after the inspection"));
                }
                if event == "lost and saved again" {
                    outside(&f, "synthetic-2");
                }
                let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
                assert_eq!(key.as_str(), "synthetic-2");
                if status(&f) != "unchecked" {
                    wrong.push((source, legacy, event, "after the next read"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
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
                let worker = scope.spawn(|| f.service.run_polish(&f.db, &f.gate, job, |_| {}));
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
            let change = f.service.polish.change(KeyAddress::GroqSpeech);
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
        assert!(f
            .service
            .remove(&f.db, id.as_str(), |_| unreachable!())
            .is_err());
        assert_ne!(f.entry(Groq, Transcription).generation, invalid.generation);
        assert_eq!(f.entry(Groq, Transcription).presence, Presence::Unknown);
    }
}
