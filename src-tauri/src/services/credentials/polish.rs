//! One authority for every saved key. It observes keys in memory only, and nothing it does
//! grants permission to send text.
use super::{
    delete_confirmed, service_name, validate_api_key, CredentialService, CredentialStore,
    DeleteOutcome,
};
use crate::providers::keys::{GroqSlot, KeyAddress, KeyProvider};
#[cfg(test)]
use crate::providers::ProviderId;
use crate::services::local_engine::Supervisor;
use crate::services::polish::{Grant, HostedModel, Polish, WeakPolish};
use crate::storage::{
    EchoStorage, KeyRecord, KeyStatus, PersistedSettings, SettingsUpdate, StorageError,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Presence {
    Unknown,
    Missing,
    Saved,
    Invalid,
    Unavailable,
}

/// What the last AI Correction check found. It lasts for this session and only for the key it
/// was about, and it says nothing about transcription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Access {
    Unchecked,
    Confirmed,
    Denied,
}

#[derive(Clone, Serialize)]
struct Entry {
    provider: KeyProvider,
    presence: Presence,
    generation: String,
    access: Access,
    /// The saved marker. `null` until `Snapshot::describe` reads it, or when it cannot.
    saved: Option<bool>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    operation_id: String,
    provider: KeyProvider,
    action: &'static str,
    phase: &'static str,
}

/// What a comparison found. The keys and their fingerprints stay in native code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Compared {
    Different,
    Equal,
    Speech,
    Legacy,
    None,
}

#[derive(Clone, Serialize)]
struct ComparedKeys {
    generation: String,
    outcome: Compared,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    sequence: u64,
    entries: [Entry; KeyProvider::ALL.len()],
    /// The Groq item both features use, once the user has chosen one.
    groq_item: Option<GroqSlot>,
    comparison: Option<ComparedKeys>,
    operation: Option<Operation>,
    error_code: Option<&'static str>,
}

impl Snapshot {
    pub(crate) fn succeeded(&self) -> bool {
        self.error_code.is_none()
    }
    /// Adds what the saved settings say, without a key operation.
    pub(crate) fn describe(mut self, settings: &PersistedSettings) -> Self {
        self.groq_item = settings.groq_slot;
        for entry in &mut self.entries {
            entry.saved = Some(settings.key_saved_for(entry.provider));
        }
        self
    }
}

pub(crate) enum Action {
    Inspect,
    Create(String),
    Replace(String),
    Delete,
    /// Read both Groq items and say only which exist and whether they match.
    Compare,
    /// Use one Groq item for both features, as the last comparison offered.
    Choose(GroqSlot),
    /// Ask the provider once whether this key may use the correction model.
    Check(HostedModel),
}

impl Action {
    /// Whether the action leaves a correction permission in place while it runs.
    fn keeps_permission(&self) -> bool {
        matches!(self, Self::Compare | Self::Check(_))
    }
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
    /// How often a provider refused the key here, and how many of those are still being saved.
    refusals: u64,
    unsaved_refusals: usize,
}

/// The item an inspection found, and the key it found there.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SavedKey {
    address: KeyAddress,
    identity: [u8; 32],
}

struct Record {
    provider: KeyProvider,
    presence: Presence,
    generation: String,
    /// The answer of the last correction check, for as long as its key is current.
    access: Option<(KeyRef, Access)>,
    /// The item this row describes. The Groq row has none until an inspection finds which item
    /// is selected.
    address: Option<KeyAddress>,
    identity: Option<[u8; 32]>,
    inspected: bool,
    writers: usize,
}

impl Record {
    fn new(provider: KeyProvider) -> Self {
        Self {
            provider,
            presence: Presence::Unknown,
            generation: uuid(),
            access: None,
            address: only_address(provider),
            identity: None,
            inspected: false,
            writers: 0,
        }
    }
    fn set(&mut self, observation: Observation, inspected: bool) {
        self.generation = uuid();
        self.presence = observation.presence;
        self.identity = observation.identity;
        self.inspected = inspected;
        self.address = only_address(self.provider).or(observation.address);
    }
    fn revoke(&mut self) {
        self.set(Observation::absent(Presence::Unknown), false);
    }
}

/// The item of a company that has only one. Groq has two, so its row starts without one.
fn only_address(provider: KeyProvider) -> Option<KeyAddress> {
    (provider != KeyProvider::Groq).then(|| provider.address(None))
}

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

/// The usable keys one comparison found. A key change or another operation discards it.
#[derive(PartialEq, Eq)]
struct Comparison {
    generation: String,
    found: GroqKeys,
}

/// Fingerprints of the usable keys in the speech item and in AI Correction's own item.
#[derive(Clone, Copy, PartialEq, Eq)]
struct GroqKeys {
    speech: Option<[u8; 32]>,
    legacy: Option<[u8; 32]>,
}

impl GroqKeys {
    fn outcome(self) -> Compared {
        match (self.speech, self.legacy) {
            (None, None) => Compared::None,
            (Some(_), None) => Compared::Speech,
            (None, Some(_)) => Compared::Legacy,
            (speech, legacy) if speech == legacy => Compared::Equal,
            _ => Compared::Different,
        }
    }
    /// The key at the item, if the comparison offered that item.
    fn offered(self, slot: GroqSlot) -> Result<Option<[u8; 32]>> {
        match (slot, self.outcome()) {
            // The first Groq key is always saved at the speech item.
            (GroqSlot::Speech, Compared::None) => Ok(None),
            (GroqSlot::Speech, Compared::Different | Compared::Equal | Compared::Speech) => {
                Ok(self.speech)
            }
            (GroqSlot::Legacy, Compared::Different | Compared::Legacy) => Ok(self.legacy),
            _ => Err("invalid_request"),
        }
    }
}

struct State {
    sequence: u64,
    records: [Record; KeyProvider::ALL.len()],
    items: [Item; KeyAddress::ALL.len()],
    comparison: Option<Comparison>,
    operation: Option<Operation>,
    error: Option<&'static str>,
    closed: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            sequence: 0,
            items: Default::default(),
            comparison: None,
            operation: None,
            error: None,
            closed: false,
            records: KeyProvider::ALL.map(Record::new),
        }
    }
}

impl State {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            sequence: self.sequence,
            entries: self.records.each_ref().map(|row| Entry {
                provider: row.provider,
                presence: row.presence,
                generation: row.generation.clone(),
                access: row
                    .access
                    .filter(|(key, _)| self.key(key.address) == *key)
                    .map_or(Access::Unchecked, |(_, access)| access),
                saved: None,
            }),
            groq_item: None,
            comparison: self.comparison.as_ref().map(|comparison| ComparedKeys {
                generation: comparison.generation.clone(),
                outcome: comparison.found.outcome(),
            }),
            operation: self.operation.clone(),
            error_code: self.error,
        }
    }
    fn changed(&mut self) -> Snapshot {
        self.sequence += 1;
        self.snapshot()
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
        if is_groq(address) {
            self.comparison = None;
        }
    }
    /// The item may hold another key from now on. The next key found there is not trusted with
    /// the saved status, unless Echo knows that the status is about that very key.
    fn doubt(&mut self, address: KeyAddress) {
        let described = &mut self.items[address as usize].described;
        if matches!(described, Described::Unread) {
            *described = Described::Unknown;
        }
    }
    /// Rows that describe `address`. A Groq row without an item may be about to describe either
    /// one, so any Groq address includes it.
    fn rows(&self, address: KeyAddress) -> Vec<usize> {
        let groq = is_groq(address);
        let describes = |row: &Record| match row.address {
            Some(described) => described == address,
            None => groq,
        };
        (0..self.records.len())
            .filter(|index| describes(&self.records[*index]))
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
        // Comparing and checking prove their own keys, so a row that changed does not stop them.
        let current = &self.records[job.provider as usize].generation;
        if !job.action.keeps_permission() && *current != job.generation {
            return Err("stale_generation");
        }
        Ok(())
    }
}

fn is_groq(address: KeyAddress) -> bool {
    matches!(address, KeyAddress::GroqSpeech | KeyAddress::GroqLegacy)
}

pub(crate) struct Job {
    _setup: Arc<()>,
    id: String,
    generation: String,
    provider: KeyProvider,
    serial: u64,
    expected: Option<[u8; 32]>,
    /// The comparison a choice was offered from.
    comparison: Option<Comparison>,
    action: Action,
    /// The store took the change, or the Groq choice committed. From then on no failure may be
    /// reported as if nothing had happened.
    landed: Cell<bool>,
}

impl Job {
    /// Whether no dictation has started since the job began.
    fn undisturbed(&self, gate: &Supervisor) -> bool {
        gate.transition()
            .is_ok_and(|transition| transition.serial() == self.serial)
    }
}

/// What a finished job leaves behind.
enum Done {
    Observed(Observation),
    Compared(GroqKeys),
    Chosen,
    Checked(KeyRef, Access),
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
    /// The item whose key was refused, if that is what changed.
    refused: Option<KeyAddress>,
}
impl Drop for KeyChange<'_> {
    fn drop(&mut self) {
        let mut state = self.authority.state.lock().unwrap();
        if let Some(address) = self.refused {
            state.items[address as usize].unsaved_refusals -= 1;
        }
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
        let publish = self.manager()?.invalidate(&row.generation, None)?;
        Some(Box::new(publish))
    }

    fn with_saved<T>(
        &self,
        grant: &Grant,
        check: impl FnOnce(Polish, SavedKey) -> Result<T>,
    ) -> Result<T> {
        let state = self.state.lock().unwrap();
        let row = &state.records[grant.provider as usize];
        if state.closed
            || row.writers != 0
            || row.generation != grant.credential_generation
            || row.presence != Presence::Saved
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

    /// Ends one correction permission, for a key that could not be used.
    fn reject(&self, grant: &Grant, reason: Presence) {
        self.end(grant, reason, None, Access::Unchecked);
    }

    /// The provider refused a correction. That says nothing about transcription, so the key and
    /// its other uses continue.
    fn deny(&self, grant: &Grant) {
        self.end(grant, Presence::Unknown, None, Access::Denied);
    }

    /// `lost` is the key an item was read for and no longer gave. Every use of that key ends,
    /// even when this permission has already ended, unless the key had changed since the read
    /// began. The new reference stands for what the item holds now.
    fn end(
        &self,
        grant: &Grant,
        reason: Presence,
        lost: Option<KeyRef>,
        access: Access,
    ) -> Option<KeyRef> {
        let mut state = self.state.lock().unwrap();
        let lost = lost.filter(|key| !state.closed && state.key(key.address) == *key);
        let index = grant.provider as usize;
        let own = state.records[index].generation == grant.credential_generation;
        let notify = self.manager().filter(|_| own).and_then(|manager| {
            let only = lost.is_none().then_some(grant);
            manager.invalidate(&grant.credential_generation, only)
        });
        let mut event = None;
        if own && (lost.is_some() || notify.is_some()) {
            let address = state.records[index].address;
            state.records[index].set(Observation::absent(reason), false);
            if access != Access::Unchecked {
                let key = address.map(|address| state.key(address));
                state.records[index].access = key.map(|key| (key, access));
            }
            event = Some(state.changed());
        }
        let change = lost.map(|KeyRef { address, .. }| {
            state.renew(address);
            if reason != Presence::Unavailable {
                state.doubt(address);
            }
            // Inspected again since, and that inspection found the key that is gone now.
            let row = &state.records[index];
            let again = row.address == Some(address) && row.identity.is_some();
            let rows = again.then_some(index);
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
        state.comparison = None;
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
            refused: None,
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
    pub(super) fn current(&self, address: KeyAddress) -> KeyRef {
        self.state.lock().unwrap().key(address)
    }
    /// How often a provider refused the key at `address`, or nothing while the status of a
    /// refused key is still being saved. Asked before the saved settings are read, it leaves no
    /// moment in which a refusal can hide. One that has ended is in those settings, and a later
    /// one changes the number.
    pub(super) fn refusals(&self, address: KeyAddress) -> Option<u64> {
        let item = &self.state.lock().unwrap().items[address as usize];
        (item.unsaved_refusals == 0).then_some(item.refusals)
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
        // Comparing and checking read a key without changing what the row says about it.
        let inspecting = state
            .operation
            .as_ref()
            .filter(|op| !matches!(op.action, "compare" | "check"))
            .map(|op| op.provider as usize);
        rows.retain(|index| {
            let row = &state.records[*index];
            inspecting == Some(*index)
                || differs(row.identity)
                || (row.inspected && row.identity != identity)
                // The key is there and readable after all.
                || matches!(row.presence, Presence::Missing | Presence::Unavailable)
        });
        if rotated {
            state.renew(address);
        } else {
            state.items[address as usize].described = Described::Key(found);
        }
        let change = self.begin_change(&mut state, rows);
        (state.key(address), rotated, change)
    }
    /// What an explicit read found at `address`. Anything but the key Echo last saw there ends
    /// every use of that key. `job` reports its own row unless it keeps the permission. The
    /// first value is true when the saved status is about another key and the caller must save
    /// "unchecked".
    fn inspected(
        &self,
        address: KeyAddress,
        identity: Option<[u8; 32]>,
        job: &Job,
    ) -> (bool, KeyChange<'_>) {
        let mut state = self.state.lock().unwrap();
        let mut rows = state.rows(address);
        rows.retain(|row| {
            let known = state.records[*row].identity;
            known.is_some() && known != identity
        });
        if !job.action.keeps_permission() {
            rows.retain(|row| *row != job.provider as usize);
        }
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
        let mut change = self.begin_change(&mut state, rows);
        let item = &mut state.items[key.address as usize];
        item.refusals += 1;
        item.unsaved_refusals += 1;
        change.refused = Some(key.address);
        Some((state.key(key.address), change))
    }
    pub fn begin(
        &self,
        gate: &Supervisor,
        provider: KeyProvider,
        generation: &str,
        action: Action,
    ) -> Result<Job> {
        let allowed = match &action {
            Action::Compare | Action::Choose(_) => provider == KeyProvider::Groq,
            Action::Check(model) => model.provider() == provider,
            _ => true,
        };
        if !allowed {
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
        let index = provider as usize;
        if state.records[index].writers != 0 {
            return Err("busy");
        }
        // A choice is proved by its comparison, and every other action by its row.
        let choosing = matches!(action, Action::Choose(_));
        let current = if choosing {
            state.comparison.as_ref().map(|found| &found.generation)
        } else {
            Some(&state.records[index].generation)
        };
        if current.map(String::as_str) != Some(generation) {
            return Err("stale_generation");
        }
        let row = &state.records[index];
        let present = row.inspected && row.identity.is_some();
        let name = match &action {
            Action::Inspect => "inspect",
            Action::Create(_) if row.inspected && row.presence == Presence::Missing => "create",
            Action::Replace(_) if present => "replace",
            Action::Delete if present => "delete",
            Action::Compare => "compare",
            Action::Choose(_) => "choose",
            Action::Check(_) => "check",
            _ => return Err("stale_generation"),
        };
        let expected = row.identity;
        let mut notify = None;
        if !action.keeps_permission() {
            notify = self.invalidate(row);
            state.records[index].revoke();
        }
        let comparison = match action {
            Action::Check(_) => None,
            _ => state.comparison.take().filter(|_| choosing),
        };
        let job = Job {
            _setup: setup,
            id: uuid(),
            generation: state.records[index].generation.clone(),
            provider,
            serial,
            expected,
            comparison,
            action,
            landed: Cell::new(false),
        };
        state.operation = Some(Operation {
            operation_id: job.id.clone(),
            provider,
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
    /// Passes the point where `job` can still be cancelled, and starts `phase`.
    fn advance(&self, job: &Job, phase: &'static str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.check(job)?;
        state.operation.as_mut().unwrap().phase = phase;
        let event = state.changed();
        drop(state);
        self.publish(event);
        Ok(())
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
    /// The key without the spaces around it, if its contents can be one.
    pub(super) fn checked(mut self) -> std::result::Result<Self, String> {
        self.key = validate_api_key(&self.key)?.to_owned();
        Ok(self)
    }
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

/// The item a correction may use now, from saved metadata alone. Groq has two items, so its
/// key serves AI Correction only after the user compared them and chose one for both features.
pub(crate) fn check_markers(
    db: &EchoStorage,
    provider: KeyProvider,
) -> std::result::Result<KeyAddress, Presence> {
    let settings = db
        .read_settings()
        .map_err(|_| Presence::Unavailable)?
        .settings;
    if provider == KeyProvider::Groq && settings.groq_slot.is_none() {
        return Err(Presence::Unknown);
    }
    if !settings.key_saved_for(provider) {
        return Err(Presence::Missing);
    }
    if refused(&settings, provider) {
        return Err(Presence::Invalid);
    }
    Ok(provider.address(settings.groq_slot))
}

/// Whether the provider last refused the saved key.
pub(crate) fn refused(settings: &PersistedSettings, provider: KeyProvider) -> bool {
    let account = provider.address(None).account();
    settings
        .provider_key_statuses
        .get(account)
        .is_some_and(|status| status == KeyStatus::Invalid.as_str())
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

    pub fn deny(&self, grant: &Grant) {
        self.authority.deny(grant)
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
        let saved = markers.as_ref().ok_or(Presence::Unavailable)?;
        let address = check_markers(saved.storage(), grant.provider)?;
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
        let key = self
            .authority
            .end(grant, reason, Some(expected), Access::Unchecked);
        // Another program replaced or removed the key. Without the accessor, or when the commit
        // fails, the next read of the key saves this instead.
        let record = match reason {
            Presence::Missing => Some(KeyRecord::item(false)),
            _ => found.map(|_| KeyRecord::checked(KeyStatus::Unchecked)),
        };
        let markers = markers.and_then(|markers| markers.upgrade());
        if let (Some(key), Some(record), Some(markers)) = (key, record, markers) {
            let admitted = || self.authority.is_current(key);
            if let Ok(update) = markers.storage().record_key(address, record, admitted) {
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
    /// Runs `activate` for the key an inspection found, if that key may serve AI Correction and
    /// is still the one both features use.
    pub fn permit<T>(
        &self,
        storage: &EchoStorage,
        grant: &Grant,
        activate: impl FnOnce(Polish, Reader) -> Result<T>,
    ) -> Result<T> {
        let address = check_markers(storage, grant.provider).map_err(|_| "stale_generation")?;
        self.polish.with_saved(grant, |manager, saved| {
            if saved.address != address {
                return Err("stale_generation");
            }
            let reader = Reader {
                authority: self.polish.clone(),
                store: self.store.clone(),
                saved,
            };
            activate(manager, reader)
        })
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

    /// Reads one item for `job` and closes every use of a key that is no longer there. The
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
        let (changed, _change) = self.polish.inspected(address, identity, job);
        let found = found?;
        // Another program replaced the key, so the last answer was about another one, or it
        // removed the key.
        let record = match identity {
            None => Some(KeyRecord::item(false)),
            Some(_) => changed.then(|| KeyRecord::checked(KeyStatus::Unchecked)),
        };
        if let Some(record) = record {
            self.record(db, address, record, identity, publish)
                .map_err(|_| "io_failed")?;
        }
        Ok(found)
    }

    fn sample(
        &self,
        db: &EchoStorage,
        job: &Job,
        address: KeyAddress,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<Observation> {
        let mut found = self.read_for(db, job, address, publish)?;
        // A key the provider refused can be replaced or removed, and not used. The read has
        // already cleared a refusal that was about another key.
        let settings = db.read_settings().map_err(|_| "io_failed")?.settings;
        if found.presence == Presence::Saved && refused(&settings, job.provider) {
            found.presence = Presence::Invalid;
        }
        Ok(found)
    }

    fn groq_keys(
        &self,
        db: &EchoStorage,
        job: &Job,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<GroqKeys> {
        let usable = |address| -> Result<_> {
            let found = self.read_for(db, job, address, publish)?;
            Ok(found.identity.filter(|_| found.presence == Presence::Saved))
        };
        Ok(GroqKeys {
            speech: usable(KeyAddress::GroqSpeech)?,
            legacy: usable(KeyAddress::GroqLegacy)?,
        })
    }

    /// Locks both Groq items. Nothing else holds two items, so the order cannot deadlock.
    fn lock_groq(&self) -> Result<[std::sync::MutexGuard<'_, ()>; 2]> {
        let lock = |address| self.lock_item(address).map_err(|_| "io_failed");
        Ok([lock(KeyAddress::GroqSpeech)?, lock(KeyAddress::GroqLegacy)?])
    }

    /// Reads both Groq items twice. It never copies, renames or removes one.
    fn compare(
        &self,
        db: &EchoStorage,
        job: &Job,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<GroqKeys> {
        let _items = self.lock_groq()?;
        let found = self.groq_keys(db, job, publish)?;
        self.polish.state.lock().unwrap().check(job)?;
        if found != self.groq_keys(db, job, publish)? {
            return Err("identity_changed");
        }
        Ok(found)
    }

    /// Makes both features use `slot`, if both items still hold what the comparison found.
    fn choose(
        &self,
        db: &EchoStorage,
        gate: &Supervisor,
        job: &Job,
        slot: GroqSlot,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<()> {
        let _items = self.lock_groq()?;
        let compared = job.comparison.as_ref().ok_or("stale_generation")?.found;
        let chosen = compared.offered(slot)?;
        let settings = db.read_settings().map_err(|_| "io_failed")?.settings;
        // Without a key there is nothing to switch to, so an earlier choice stays.
        if chosen.is_none() && settings.groq_slot.is_some() {
            return Err("invalid_request");
        }
        if compared != self.groq_keys(db, job, publish)? {
            return Err("identity_changed");
        }
        let transition = gate.transition().map_err(|_| "busy")?;
        if transition.serial() != job.serial {
            return Err("busy");
        }
        self.polish.advance(job, "committing")?;
        let (address, other) = match slot {
            GroqSlot::Speech => (KeyAddress::GroqSpeech, KeyAddress::GroqLegacy),
            GroqSlot::Legacy => (KeyAddress::GroqLegacy, KeyAddress::GroqSpeech),
        };
        // Every key taken from the other item ends here. The job's own row closed when it began,
        // and with it any correction permission.
        self.polish.state.lock().unwrap().renew(other);
        let adopt = || match chosen {
            Some(_) => self
                .record(db, address, KeyRecord::present(), chosen, publish)
                .map_err(|_| "io_failed"),
            None => Ok(()),
        };
        // The speech item has metadata before it is chosen, the correction item only after.
        if slot == GroqSlot::Speech {
            adopt()?;
        }
        let update = loop {
            let current = db.read_settings().map_err(|_| "io_failed")?;
            if current.settings.groq_slot == Some(slot) {
                break None;
            }
            let metadata = (slot == GroqSlot::Legacy).then_some((true, KeyStatus::Unchecked));
            match db.select_groq(current.revision, slot, metadata) {
                Ok(update) => break Some(update),
                Err(StorageError::RevisionConflict { .. }) => continue,
                Err(_) => return Err("io_failed"),
            }
        };
        job.landed.set(true);
        if let Some(update) = update {
            publish(&update);
        }
        if slot == GroqSlot::Legacy {
            adopt()?;
        }
        Ok(())
    }

    /// Whether the item holds what the job asked for, after the OS accepted the change. A
    /// dictation that started since leaves the answer open, so no metadata is saved for it.
    fn verify(
        &self,
        gate: &Supervisor,
        job: &Job,
        address: KeyAddress,
        expected: Option<[u8; 32]>,
        deleted: Option<DeleteOutcome>,
    ) -> Result<Observation> {
        self.polish.advance(job, "verifying")?;
        let after = match deleted {
            // The deletion that said so is the evidence. The key is never read to find out.
            Some(DeleteOutcome::Deleted | DeleteOutcome::NotFound) => {
                Observation::absent(Presence::Missing)
            }
            Some(DeleteOutcome::Unconfirmed) => return Err("unconfirmed"),
            None => self.observe_item(address)?,
        };
        if after.identity != expected || !job.undisturbed(gate) {
            return Err("unconfirmed");
        }
        Ok(after)
    }

    fn work(
        &self,
        db: &EchoStorage,
        gate: &Supervisor,
        job: &Job,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<Done> {
        self.polish.state.lock().unwrap().check(job)?;
        match job.action {
            Action::Compare => return self.compare(db, job, publish).map(Done::Compared),
            Action::Choose(slot) => {
                return self
                    .choose(db, gate, job, slot, publish)
                    .map(|()| Done::Chosen)
            }
            _ => {}
        }
        let locked = self
            .lock_selected(db, job.provider, || "io_failed".into())
            .map_err(|_| "io_failed")?;
        let address = locked.address;
        let before = self.sample(db, job, address, publish)?;
        self.polish.state.lock().unwrap().check(job)?;
        let key = match &job.action {
            Action::Create(key) | Action::Replace(key) => Some(key.as_str()),
            Action::Delete => None,
            _ => {
                if before != self.sample(db, job, address, publish)? {
                    return Err("identity_changed");
                }
                // The key may have been saved by another version of Echo or by another program.
                if before.presence == Presence::Saved {
                    let present = KeyRecord::present();
                    self.record(db, address, present, before.identity, publish)
                        .map_err(|_| "io_failed")?;
                }
                return Ok(Done::Observed(before));
            }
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
        self.polish.advance(job, "committing")?;
        {
            // This job's row closed when it began. Other uses of the same item end now.
            let mut state = self.polish.state.lock().unwrap();
            state.renew(address);
            state.doubt(address);
        }
        let (service, account) = (service_of(address), address.account());
        // Only a store that refuses the change says for certain that the item is as it was.
        job.landed.set(true);
        let result = match key {
            Some(key) => self.store.write_item(service, account, key).map(|()| None),
            None => delete_confirmed(|| self.store.delete_item(service, account)).map(Some),
        };
        drop(transition);
        job.landed.set(result.is_ok());
        let deleted = result.map_err(|_| "io_failed")?;
        let expected = key.map(fingerprint);
        let after = self
            .verify(gate, job, address, expected, deleted)
            .inspect_err(|_| {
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
        Ok(Done::Observed(after))
    }

    /// Reads the selected key for one admitted correction check. The check is announced as sent
    /// from here on, so it can no longer be cancelled.
    pub fn key_to_check(
        &self,
        db: &EchoStorage,
        job: &Job,
        publish: impl FnOnce(&SettingsUpdate),
    ) -> Result<ResolvedKey> {
        self.polish.state.lock().unwrap().check(job)?;
        match check_markers(db, job.provider) {
            Ok(_) | Err(Presence::Invalid) => {}
            Err(Presence::Unavailable) => return Err("io_failed"),
            Err(_) => return Err("missing_key"),
        }
        let key = self
            .resolve_key(db, job.provider, publish)
            .map_err(|_| "io_failed")?;
        self.polish.advance(job, "verifying")?;
        if !key.is_current() {
            return Err("stale_generation");
        }
        Ok(key)
    }

    /// Ends an admitted correction check. `allowed` is what the provider answered, or nothing
    /// when it gave no answer about the key.
    pub fn finish_check(
        &self,
        gate: &Supervisor,
        job: Job,
        checked: Result<(ResolvedKey, Option<bool>)>,
    ) -> Result<Snapshot> {
        let done = checked.and_then(|(key, allowed)| {
            let access = match allowed.ok_or("check_failed")? {
                true => Access::Confirmed,
                false => Access::Denied,
            };
            Ok(Done::Checked(key.reference, access))
        });
        self.finish(gate, job, done)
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
        self.finish(gate, job, result)
    }

    fn finish(&self, gate: &Supervisor, job: Job, result: Result<Done>) -> Result<Snapshot> {
        let transition = gate.transition().ok();
        let landed = job.landed.get();
        // An answer from the provider, and a change that has landed, stay true when a dictation
        // started meanwhile.
        let current = matches!(job.action, Action::Check(_))
            || landed
            || transition
                .as_ref()
                .is_some_and(|t| t.serial() == job.serial);
        let mut state = self.polish.state.lock().unwrap();
        if state.closed {
            return Err(if landed { "unconfirmed" } else { "closed" });
        }
        let mut result = state
            .check(&job)
            .and(if current { result } else { Err("busy") });
        if landed {
            result = result.map_err(|_| "unconfirmed");
        }
        let index = job.provider as usize;
        let mut notify = None;
        match result {
            Ok(Done::Observed(observation)) => {
                let inspected = matches!(job.action, Action::Inspect);
                state.records[index].set(observation, inspected);
            }
            Ok(Done::Compared(found)) => {
                let generation = uuid();
                state.comparison = Some(Comparison { generation, found });
            }
            Ok(Done::Chosen) => {}
            Ok(Done::Checked(key, _)) if state.key(key.address) != key => {
                result = Err("stale_generation");
            }
            Ok(Done::Checked(key, access)) => {
                // The provider refused the model, so a permission to use it is worth nothing.
                if access == Access::Denied {
                    notify = self.polish.invalidate(&state.records[index]);
                    state.records[index].revoke();
                }
                state.records[index].access = Some((key, access));
            }
            Err("io_failed" | "unconfirmed") if !job.action.keeps_permission() => {
                state.records[index].set(Observation::absent(Presence::Unavailable), false);
            }
            Err(_) => {} // Admission already revoked the previous generation.
        }
        state.operation = None;
        state.error = result.err();
        let event = state.changed();
        drop(state);
        drop(transition);
        drop(job);
        if let Some(notify) = notify {
            notify();
        }
        self.polish.publish(event.clone());
        Ok(event)
    }
}
/// Tests drive the key editor the way the dashboard does: look first, then change what was found.
#[cfg(test)]
impl CredentialService {
    fn edit(
        &self,
        storage: &EchoStorage,
        provider: KeyProvider,
        change: impl FnOnce(bool) -> Option<Action>,
        publish: &dyn Fn(&SettingsUpdate),
    ) -> Result<bool> {
        let gate = Supervisor::default();
        let run = |action| {
            let row = |snapshot: Snapshot| {
                let mut rows = snapshot.entries.into_iter();
                rows.find(|row| row.provider == provider).unwrap()
            };
            let generation = row(self.polish.snapshot()?).generation;
            let job = self.polish.begin(&gate, provider, &generation, action)?;
            let after = self.run_polish(storage, &gate, job, publish)?;
            after.error_code.map_or(Ok(row(after)), Err)
        };
        let found = run(Action::Inspect)?.presence != Presence::Missing;
        change(found).map(run).transpose()?;
        Ok(found)
    }

    pub(crate) fn save(
        &self,
        storage: &EchoStorage,
        provider: ProviderId,
        key: &str,
        publish: impl Fn(&SettingsUpdate),
    ) -> std::result::Result<(), String> {
        let key = validate_api_key(key)?.to_owned();
        let change = |found| {
            Some(match found {
                true => Action::Replace(key),
                false => Action::Create(key),
            })
        };
        self.edit(storage, provider.key_provider(), change, &publish)?;
        Ok(())
    }

    pub(crate) fn remove(
        &self,
        storage: &EchoStorage,
        provider: ProviderId,
        publish: impl Fn(&SettingsUpdate),
    ) -> Result<DeleteOutcome> {
        let change = |found: bool| found.then_some(Action::Delete);
        match self.edit(storage, provider.key_provider(), change, &publish) {
            Ok(true) => Ok(DeleteOutcome::Deleted),
            Ok(false) => Ok(DeleteOutcome::NotFound),
            Err("unconfirmed") => Ok(DeleteOutcome::Unconfirmed),
            Err(error) => Err(error),
        }
    }
}

/// Puts a key in the item, makes both features use it when it is a Groq item, and returns the
/// generation an inspection gave it. Every item gets a key of its own.
#[cfg(test)]
pub(crate) fn fixture_saved(
    service: &CredentialService,
    db: &EchoStorage,
    gate: &Supervisor,
    address: KeyAddress,
) -> String {
    let slot = match address {
        KeyAddress::GroqSpeech => Some(GroqSlot::Speech),
        KeyAddress::GroqLegacy => Some(GroqSlot::Legacy),
        _ => None,
    };
    let provider = KeyProvider::ALL
        .into_iter()
        .find(|provider| provider.address(slot) == address)
        .unwrap();
    let key = format!("fixture-{}", address.account());
    service
        .store
        .write_item(service_of(address), address.account(), &key)
        .unwrap();
    let generation = |snapshot: Snapshot| snapshot.entries[provider as usize].generation.clone();
    let current = || generation(service.polish.snapshot().unwrap());
    let run = |generation: &str, action| {
        let job = service.polish.begin(gate, provider, generation, action);
        let after = service.run_polish(db, gate, job.unwrap(), |_| {}).unwrap();
        assert_eq!(after.error_code, None);
        after
    };
    if let Some(slot) = slot {
        let compared = run(&current(), Action::Compare).comparison.unwrap();
        run(&compared.generation, Action::Choose(slot));
    }
    generation(run(&current(), Action::Inspect))
}

#[cfg(test)]
mod tests {
    use super::super::{tests::CountingStore, AccountStore, CredentialService, CredentialStore};
    use super::*;
    use crate::storage::test_support::initialized;
    use Action::*;
    use KeyProvider::{Anthropic, Groq};

    const SPEECH: KeyAddress = KeyAddress::GroqSpeech;
    const LEGACY: KeyAddress = KeyAddress::GroqLegacy;

    struct Fixture {
        _dir: tempfile::TempDir,
        store: CountingStore,
        service: CredentialService,
        db: EchoStorage,
        gate: Arc<Supervisor>,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = CountingStore::default();
            Self {
                db: initialized(&dir.path().join("settings.sqlite3")),
                service: CredentialService::new(store.clone()),
                store,
                gate: Arc::default(),
                _dir: dir,
            }
        }
        fn entry(&self, provider: KeyProvider) -> Entry {
            let snapshot = self.service.polish.snapshot().unwrap();
            snapshot.entries[provider as usize].clone()
        }
        fn begin(&self, entry: &Entry, action: Action) -> Result<Job> {
            let authority = &self.service.polish;
            authority.begin(&self.gate, entry.provider, &entry.generation, action)
        }
        fn run(&self, job: Job) -> Snapshot {
            self.service
                .run_polish(&self.db, &self.gate, job, |_| {})
                .unwrap()
        }
        fn inspect(&self, provider: KeyProvider) -> Entry {
            self.run(self.begin(&self.entry(provider), Inspect).unwrap());
            self.entry(provider)
        }
        /// Changes an item the way another program would.
        fn outside(&self, address: KeyAddress, key: &str) {
            let store = &self.store;
            store
                .write_item(service_of(address), address.account(), key)
                .unwrap();
        }
        fn lose(&self, address: KeyAddress) {
            let (service, account) = (service_of(address), address.account());
            self.store.delete_item(service, account).unwrap();
        }
        fn items(&self) -> std::collections::BTreeMap<(String, String), String> {
            self.store.0.lock().unwrap().values.clone()
        }
        /// Selects an item without a comparison, as an earlier session left it.
        fn select(&self, slot: GroqSlot) {
            let revision = self.db.read_settings().unwrap().revision;
            let empty = (slot == GroqSlot::Legacy).then_some((false, KeyStatus::Unchecked));
            self.db.select_groq(revision, slot, empty).unwrap();
        }
        fn compare(&self) -> Snapshot {
            self.run(self.begin(&self.entry(Groq), Compare).unwrap())
        }
        fn choice(&self, compared: &Snapshot, slot: GroqSlot) -> Result<Job> {
            let generation = &compared.comparison.as_ref().unwrap().generation;
            let authority = &self.service.polish;
            authority.begin(&self.gate, Groq, generation, Choose(slot))
        }
        fn settings(&self) -> PersistedSettings {
            self.db.read_settings().unwrap().settings
        }
        /// Runs `statement` on the settings database from outside Echo's own connection.
        fn sql(&self, statement: &str) {
            sql(self._dir.path(), statement)
        }
    }
    fn sql(dir: &std::path::Path, statement: &str) {
        rusqlite::Connection::open(dir.join("settings.sqlite3"))
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    }

    #[test]
    fn shared_mutations_consume_inspection_and_preserve_inactive_items() {
        for address in KeyAddress::ALL {
            let mut f = Fixture::new();
            let provider = KeyProvider::ALL
                .into_iter()
                .find(|key| {
                    [None, Some(GroqSlot::Legacy)]
                        .map(|s| key.address(s))
                        .contains(&address)
                })
                .unwrap();
            if address == LEGACY {
                f.select(GroqSlot::Legacy);
            }
            for other in KeyAddress::ALL
                .into_iter()
                .filter(|other| *other != address)
            {
                f.outside(other, &format!("inactive-{}", other.account()));
            }
            let inactive = f.items();
            let item = |f: &Fixture| {
                let mut items = f.items();
                let own = items.remove(&(service_of(address).into(), address.account().into()));
                assert_eq!(items, inactive, "{address:?}");
                own
            };
            let saved = |f: &Fixture| f.settings().key_saved_for(provider);
            f.store.reset_calls();

            let original = f.entry(provider);
            assert!(f.begin(&original, Create("synthetic".into())).is_err());
            let absent = f.inspect(provider);
            assert_eq!(absent.presence, Presence::Missing);
            assert!(f.begin(&absent, Delete).is_err());
            assert!(f.begin(&absent, Replace("synthetic".into())).is_err());
            f.run(f.begin(&absent, Create("synthetic".into())).unwrap());
            assert!(f.begin(&absent, Create("synthetic".into())).is_err());
            assert!(f.begin(&f.entry(provider), Delete).is_err());
            assert_eq!(item(&f).as_deref(), Some("synthetic"));
            assert!(saved(&f));
            // A restart forgets what was inspected and keeps what was saved.
            f.service = CredentialService::new(f.store.clone());
            assert_eq!(f.entry(provider).presence, Presence::Unknown);
            assert!(saved(&f));
            let found = f.inspect(provider);
            assert_eq!(found.presence, Presence::Saved);
            assert!(f.begin(&found, Create("synthetic".into())).is_err());
            f.run(f.begin(&found, Replace("replacement".into())).unwrap());
            assert_eq!(item(&f).as_deref(), Some("replacement"));
            f.run(f.begin(&f.inspect(provider), Delete).unwrap());
            assert_eq!(f.entry(provider).presence, Presence::Missing);
            assert_eq!(item(&f), None);
            assert!(!saved(&f));
            let mut read = f.store.read_accounts();
            read.dedup();
            assert_eq!(read, [address.account()], "an inactive item was read");
        }
    }

    // Keep: correction may use a key only when settings say it is saved and, for Groq, which of
    // the two items it is in. A key that rotates or disappears ends the row it was inspected in.
    #[test]
    fn selected_slot_requires_metadata_and_tracks_rotation_and_loss() {
        let id = ProviderId::GroqWhisperTurbo;
        for (slot, address, other) in [
            (GroqSlot::Speech, SPEECH, LEGACY),
            (GroqSlot::Legacy, LEGACY, SPEECH),
        ] {
            let f = Fixture::new();
            f.outside(other, "inactive");
            f.outside(address, "synthetic");
            f.service
                .save(&f.db, ProviderId::DeepgramNova3, "other", |_| {})
                .unwrap();
            assert_eq!(check_markers(&f.db, Groq), Err(Presence::Unknown));
            f.select(slot);
            assert_eq!(check_markers(&f.db, Groq), Err(Presence::Missing));
            // An inspection adopts what it finds, so the metadata exists from here on.
            let saved = f.inspect(Groq);
            assert_eq!(saved.presence, Presence::Saved);
            assert_eq!(check_markers(&f.db, Groq), Ok(address));

            f.service.save(&f.db, id, "rotated", |_| {}).unwrap();
            assert_ne!(f.entry(Groq).generation, saved.generation);
            let rotated = f.inspect(Groq);
            f.outside(address, "external");
            f.service.resolve(&f.db, id, |_| {}).unwrap();
            assert_ne!(f.entry(Groq).generation, rotated.generation);
            assert_eq!(f.entry(Groq).presence, Presence::Unknown);

            let found = f.inspect(Groq);
            f.lose(address);
            let lost = f.inspect(Groq);
            assert_eq!(lost.presence, Presence::Missing);
            assert_ne!(lost.generation, found.generation);
            assert_eq!(check_markers(&f.db, Groq), Err(Presence::Missing));
            // The other item is neither read nor chosen in its place.
            assert_eq!(f.settings().groq_slot, Some(slot));
            assert!(!f.store.read_accounts().contains(&other.account().into()));
            assert_eq!(
                f.items()[&(service_of(other).into(), other.account().into())],
                "inactive"
            );
        }
        let f = Fixture::new();
        assert_eq!(check_markers(&f.db, Anthropic), Err(Presence::Missing));
        f.outside(KeyAddress::Anthropic, "synthetic");
        f.inspect(Anthropic);
        assert_eq!(check_markers(&f.db, Anthropic), Ok(KeyAddress::Anthropic));
    }

    // Keep: comparing reads both items and tells the dashboard which exist and whether they
    // match. It changes no item, no route and no permission, and no key material leaves.
    #[test]
    fn a_groq_comparison_reports_presence_and_equality_and_changes_nothing() {
        for (speech, legacy, outcome) in [
            (
                Some("synthetic-1"),
                Some("synthetic-2"),
                Compared::Different,
            ),
            (Some("synthetic-1"), Some("synthetic-1"), Compared::Equal),
            (Some("synthetic-1"), None, Compared::Speech),
            (None, Some("synthetic-2"), Compared::Legacy),
            (None, None, Compared::None),
            (Some(" "), Some("synthetic-2"), Compared::Legacy),
        ] {
            let f = Fixture::new();
            for (address, key) in [(SPEECH, speech), (LEGACY, legacy)] {
                if let Some(key) = key {
                    f.outside(address, key);
                }
            }
            let (items, settings) = (f.items(), f.db.read_settings().unwrap());
            f.store.reset_calls();
            let compared = f.compare();
            assert_eq!(compared.error_code, None);
            assert_eq!(compared.comparison.as_ref().unwrap().outcome, outcome);
            let both = [SPEECH.account(), LEGACY.account()];
            assert_eq!(f.store.read_accounts(), both.repeat(2));
            assert_eq!(f.store.calls().len(), 8, "a comparison only reads");
            assert_eq!(
                (f.items(), f.db.read_settings().unwrap()),
                (items, settings)
            );
            let published = serde_json::to_string(&compared).unwrap();
            assert!(!published.contains("synthetic"), "{published}");
            for key in [speech, legacy].into_iter().flatten() {
                assert!(!published.contains(&format!("{:?}", fingerprint(key))));
            }
            // Leaving the choice open is not an answer. Any other operation discards it.
            f.inspect(Groq);
            assert!(f.service.polish.snapshot().unwrap().comparison.is_none());
            assert_eq!(
                f.choice(&compared, GroqSlot::Speech).err(),
                Some("stale_generation")
            );
        }
    }

    // Keep: the chosen item serves transcription, correction and the key editor. The other item
    // is never changed, and an item the comparison did not offer cannot be chosen.
    #[test]
    fn a_groq_choice_directs_both_features_to_the_item_the_comparison_offered() {
        use GroqSlot::{Legacy, Speech};
        let id = ProviderId::GroqWhisperTurbo;
        for (speech, legacy, slot, accepted) in [
            (Some("synthetic-1"), Some("synthetic-2"), Speech, true),
            (Some("synthetic-1"), Some("synthetic-2"), Legacy, true),
            (Some("synthetic-1"), Some("synthetic-1"), Speech, true),
            (Some("synthetic-1"), Some("synthetic-1"), Legacy, false),
            (Some("synthetic-1"), None, Speech, true),
            (Some("synthetic-1"), None, Legacy, false),
            (None, Some("synthetic-2"), Legacy, true),
            (None, Some("synthetic-2"), Speech, false),
            (None, None, Speech, true),
            (None, None, Legacy, false),
        ] {
            let case = format!("{speech:?} {legacy:?} {slot:?}");
            let f = Fixture::new();
            for (address, key) in [(SPEECH, speech), (LEGACY, legacy)] {
                if let Some(key) = key {
                    f.outside(address, key);
                }
            }
            let items = f.items();
            let chosen = f.run(f.choice(&f.compare(), slot).unwrap());
            assert_eq!(chosen.error_code.is_none(), accepted, "{case}");
            assert_eq!(f.items(), items, "{case}");
            assert_eq!(f.settings().groq_slot, accepted.then_some(slot), "{case}");
            if !accepted {
                continue;
            }
            let key = if slot == Speech { speech } else { legacy };
            assert_eq!(f.settings().key_saved(id), key.is_some(), "{case}");
            let Some(key) = key else { continue };
            assert_eq!(f.service.resolve(&f.db, id, |_| {}).unwrap(), key);
            assert_eq!(f.inspect(Groq).presence, Presence::Saved);
            assert_eq!(check_markers(&f.db, Groq), Ok(Groq.address(Some(slot))));
        }
    }

    // Keep: a choice is about two exact keys. Anything that moved since the comparison, or that
    // could not be read twice alike, commits nothing.
    #[test]
    fn a_changed_unstable_denied_or_cancelled_comparison_commits_nothing() {
        for case in [
            "unstable",
            "denied",
            "cancelled",
            "changed",
            "lost",
            "other changed",
            "replayed",
            "denied choice",
            "recorded",
        ] {
            let f = Fixture::new();
            f.outside(SPEECH, "synthetic-1");
            f.outside(LEGACY, "synthetic-2");
            let before = f.db.read_settings().unwrap();
            let error = match case {
                "unstable" => {
                    let store = f.store.clone();
                    f.store.pause_after_read(move || {
                        let account = SPEECH.account();
                        store
                            .write_item(service_of(SPEECH), account, "moved")
                            .unwrap();
                    });
                    let compared = f.compare();
                    assert!(compared.comparison.is_none());
                    compared.error_code
                }
                "denied" => {
                    f.store.deny_reads(true);
                    let compared = f.compare();
                    f.store.deny_reads(false);
                    assert!(compared.comparison.is_none());
                    compared.error_code
                }
                "cancelled" => {
                    let job = f.begin(&f.entry(Groq), Compare).unwrap();
                    f.service.polish.cancel(&job.id).unwrap();
                    let calls = f.store.calls();
                    let compared = f.run(job);
                    assert_eq!(f.store.calls(), calls);
                    assert!(compared.comparison.is_none());
                    compared.error_code
                }
                _ => {
                    let compared = f.compare();
                    match case {
                        "changed" => f.outside(SPEECH, "moved"),
                        "other changed" => f.outside(LEGACY, "moved"),
                        "lost" => f.lose(LEGACY),
                        "denied choice" => f.store.deny_reads(true),
                        "replayed" => {
                            let job = f.choice(&compared, GroqSlot::Speech).unwrap();
                            f.service.polish.cancel(&job.id).unwrap();
                            f.run(job);
                        }
                        // A dictation started while the choice was open.
                        _ => {}
                    }
                    match f.choice(&compared, GroqSlot::Speech) {
                        Ok(job) => {
                            if case == "recorded" {
                                drop(f.gate.admit(None).unwrap());
                            }
                            let failed = f.run(job).error_code;
                            f.store.deny_reads(false);
                            failed
                        }
                        Err(error) => Some(error),
                    }
                }
            };
            let expected = match case {
                "denied" | "denied choice" => "io_failed",
                "cancelled" => "cancelled",
                "replayed" => "stale_generation",
                "recorded" => "busy",
                _ => "identity_changed",
            };
            assert_eq!(error, Some(expected), "{case}");
            assert_eq!(f.db.read_settings().unwrap(), before, "{case}");
            // Comparing again always offers a fresh choice.
            let retried = f.compare();
            assert!(f
                .run(f.choice(&retried, GroqSlot::Speech).unwrap())
                .succeeded());
        }
    }

    // Keep: after a choice, nothing may still use the other item: not a key a dictation keeps in
    // memory, and not a permission the user gave for it.
    #[test]
    fn a_groq_choice_ends_every_kept_key_and_grant_of_the_other_item() {
        use crate::services::polish::{Action as Intent, HostedModel};
        let id = ProviderId::GroqWhisperTurbo;
        for (from, to) in [
            (GroqSlot::Speech, GroqSlot::Legacy),
            (GroqSlot::Legacy, GroqSlot::Speech),
        ] {
            let f = Fixture::new();
            let manager = Polish::new(f._dir.path().into(), Arc::default(), |_| {});
            f.service.polish.bind(&manager);
            let old = Groq.address(Some(from));
            let next = Groq.address(Some(to));
            let generation = fixture_saved(&f.service, &f.db, &f.gate, old);
            let status = manager.request(Intent::Read, "").unwrap().generation;
            manager
                .use_hosted(
                    &f.service,
                    &f.db,
                    HostedModel::Gpt,
                    &status,
                    generation.clone(),
                )
                .unwrap();
            let kept = f.service.resolve(&f.db, id, |_| {}).unwrap();
            f.outside(next, "synthetic-next");
            // Comparing alone, and cancelling the choice, end nothing.
            let compared = f.compare();
            assert!(manager.ready().is_some() && kept.is_current());

            assert!(f.run(f.choice(&compared, to).unwrap()).succeeded());
            assert!(!kept.is_current(), "{to:?}");
            assert!(manager.ready().is_none(), "{to:?}");
            assert!(
                serde_json::json!(manager.request(Intent::Read, "").unwrap())["hosted"].is_null()
            );
            assert_ne!(f.entry(Groq).generation, generation);
            assert!(!kept.refuse(|_| panic!("a late refusal reached the new item")));
            let late = f
                .service
                .record_status(&f.db, kept.reference(), KeyStatus::Valid, |_| {});
            assert_eq!(late, Ok(false));
            assert_eq!(
                f.service.resolve(&f.db, id, |_| {}).unwrap(),
                "synthetic-next"
            );
        }
    }

    // Keep: once the choice has committed both features use it, so a later failure may not be
    // reported as a choice that did not happen.
    #[test]
    fn a_failure_after_a_groq_choice_commits_says_the_choice_may_stand() {
        let f = Fixture::new();
        f.outside(SPEECH, "synthetic-1");
        f.outside(LEGACY, "synthetic-2");
        let job = f.choice(&f.compare(), GroqSlot::Legacy).unwrap();
        let dir = f._dir.path().to_owned();
        let failed = f.service.run_polish(&f.db, &f.gate, job, |update| {
            // The choice has just committed. Nothing after it can be saved or read.
            assert_eq!(update.current.settings.groq_slot, Some(GroqSlot::Legacy));
            sql(&dir, "ALTER TABLE settings RENAME TO unreadable");
        });
        f.sql("ALTER TABLE unreadable RENAME TO settings");
        assert_eq!(f.settings().groq_slot, Some(GroqSlot::Legacy));
        assert_eq!(failed.unwrap().error_code, Some("unconfirmed"));
        assert_eq!(f.inspect(Groq).presence, Presence::Saved);
    }

    // Keep: a selected item that is gone reads as missing. The other key is offered only through
    // a new comparison, and finding no key at all changes no earlier choice.
    #[test]
    fn a_lost_selection_stays_selected_until_the_user_compares_and_chooses_again() {
        use GroqSlot::{Legacy, Speech};
        let f = Fixture::new();
        f.outside(SPEECH, "synthetic-1");
        f.outside(LEGACY, "synthetic-2");
        assert!(f.run(f.choice(&f.compare(), Legacy).unwrap()).succeeded());
        f.lose(LEGACY);
        assert_eq!(f.inspect(Groq).presence, Presence::Missing);
        assert_eq!(f.settings().groq_slot, Some(Legacy));
        assert!(!f.settings().key_saved_for(Groq));

        f.lose(SPEECH);
        let none = f.compare();
        assert_eq!(none.comparison.as_ref().unwrap().outcome, Compared::None);
        assert!(!f.run(f.choice(&none, Speech).unwrap()).succeeded());
        assert_eq!(f.settings().groq_slot, Some(Legacy));

        f.outside(SPEECH, "synthetic-3");
        assert!(f.run(f.choice(&f.compare(), Speech).unwrap()).succeeded());
        assert_eq!(f.settings().groq_slot, Some(Speech));
        assert!(f.settings().key_saved_for(Groq));
    }

    // Keep: only the last check of the key that is saved now may say anything, and a refused
    // check leaves the transcription status alone.
    #[test]
    fn a_correction_check_describes_one_key_until_it_changes() {
        use crate::services::polish::HostedModel::{Gpt, Haiku};
        let f = Fixture::new();
        fixture_saved(&f.service, &f.db, &f.gate, SPEECH);
        let id = ProviderId::GroqWhisperTurbo;
        let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
        f.service
            .record_status(&f.db, key.reference(), KeyStatus::Valid, |_| {})
            .unwrap();
        let check = |allowed: Option<bool>| {
            let job = f.begin(&f.entry(Groq), Check(Gpt)).unwrap();
            let key = f.service.key_to_check(&f.db, &job, |_| {}).unwrap();
            // The request has left, so it can no longer be taken back.
            assert_eq!(f.service.polish.cancel(&job.id).err(), Some("committed"));
            f.service
                .finish_check(&f.gate, job, Ok((key, allowed)))
                .unwrap()
        };
        let access = || f.entry(Groq).access;
        assert_eq!(
            f.begin(&f.entry(Groq), Check(Haiku)).err(),
            Some("invalid_request")
        );
        assert_eq!(access(), Access::Unchecked);
        assert!(check(Some(true)).succeeded());
        assert_eq!(access(), Access::Confirmed);
        assert_eq!(f.entry(Groq).presence, Presence::Saved);
        assert_eq!(check(None).error_code, Some("check_failed"));
        assert_eq!(access(), Access::Confirmed, "no answer is not a new answer");
        assert!(check(Some(false)).succeeded());
        assert_eq!(access(), Access::Denied);
        assert_eq!(f.settings().provider_key_statuses[id.account()], "valid");
        assert!(key.is_current(), "a refused model ended transcription");

        f.service.save(&f.db, id, "synthetic-next", |_| {}).unwrap();
        assert_eq!(access(), Access::Unchecked, "an answer outlived its key");
        // A key replaced while the provider was answering takes the answer with it.
        let job = f.begin(&f.entry(Groq), Check(Gpt)).unwrap();
        let old = f.service.key_to_check(&f.db, &job, |_| {}).unwrap();
        f.outside(SPEECH, "synthetic-outside");
        f.service.resolve(&f.db, id, |_| {}).unwrap();
        let late = f.service.finish_check(&f.gate, job, Ok((old, Some(true))));
        assert_eq!(late.unwrap().error_code, Some("stale_generation"));
        assert_eq!(access(), Access::Unchecked);
    }

    #[test]
    fn speech_resolution_revokes_reuse_on_missing_or_unreadable_items() {
        for denied in [false, true] {
            let f = Fixture::new();
            let id = ProviderId::GroqWhisperTurbo;
            f.service.save(&f.db, id, "synthetic", |_| {}).unwrap();
            let saved = f.inspect(Groq);
            assert_eq!(saved.presence, Presence::Saved);
            if denied {
                f.store.deny_reads(true);
            } else {
                f.store.delete(service_name(), id).unwrap();
            }
            assert!(f.service.resolve(&f.db, id, |_| {}).is_err());
            let revoked = f.entry(Groq);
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
        fixture_saved(&f.service, &f.db, &f.gate, LEGACY);
        let saved = f.entry(Groq);
        let status = || manager.request(Intent::Read, "").unwrap();
        let activate = || {
            manager
                .use_hosted(
                    &f.service,
                    &f.db,
                    HostedModel::Gpt,
                    &status().generation,
                    saved.generation.clone(),
                )
                .unwrap()
        };
        let first = serde_json::json!(activate());
        let old = Grant {
            model_id: HostedModel::Gpt,
            provider: Groq,
            credential_generation: saved.generation.clone(),
            grant_id: first["hosted"]["grantId"].as_str().unwrap().into(),
            active: true,
            drafts: false,
        };
        let next = serde_json::json!(activate());
        assert_ne!(first["hosted"]["grantId"], next["hosted"]["grantId"]);
        f.service.polish.reject(&old, Presence::Invalid);
        assert_eq!(serde_json::json!(status()), next);
        assert_eq!(f.entry(Groq).generation, saved.generation);
        let unrelated = f.service.polish.change(KeyAddress::GroqSpeech);
        assert!(manager.ready().is_some());
        drop(unrelated);
        let job = f.begin(&saved, Inspect).unwrap();
        assert!(manager.ready().is_none());
        assert!(serde_json::json!(status())["hosted"].is_null());
        f.run(job);
        let inspected = f.entry(Groq);
        manager
            .use_hosted(
                &f.service,
                &f.db,
                HostedModel::Gpt,
                &status().generation,
                inspected.generation.clone(),
            )
            .unwrap();
        let replacement = f.begin(&inspected, Replace("synthetic".into())).unwrap();
        assert!(manager.ready().is_none());
        f.run(replacement);
        assert!(manager.ready().is_none());
        assert_ne!(f.entry(Groq).generation, inspected.generation);
    }

    // Keep: with AI Correction's Groq item selected, the editor changes the key transcription
    // uses too. The other uses end, and the shared metadata commits before the result shows.
    #[test]
    fn a_change_of_the_selected_item_reaches_every_use_of_it() {
        const ITEM: (&str, &str) = ("app.echostt.desktop.polish", "polish-groq");
        let f = Fixture::new();
        let id = ProviderId::GroqWhisperTurbo;
        f.select(GroqSlot::Legacy);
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

        let absent = f.inspect(Groq);
        assert_eq!(run(&absent, Create("synthetic-1".into())), None);
        assert_eq!(metadata(), (true, "unchecked".into()));
        assert!(settings_before_result());

        for change in ["replace", "delete"] {
            let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
            assert_eq!(f.inspect(Groq).presence, Presence::Saved);
            assert!(key.refuse(|key| {
                f.service
                    .record_status(&f.db, key, KeyStatus::Invalid, |_| {})
                    .unwrap();
            }));
            // A refused key may not be used for correction, but its editor still works.
            let refused = f.inspect(Groq);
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
        }

        // A deletion nobody confirmed keeps the marker, so the user can try again.
        f.service.save(&f.db, id, "synthetic-3", |_| {}).unwrap();
        f.store.0.lock().unwrap().unconfirmed_delete = true;
        let saved = f.inspect(Groq);
        assert_eq!(run(&saved, Delete), Some("unconfirmed"));
        assert_eq!(
            f.store.calls().iter().filter(|c| **c == "delete").count(),
            2
        );
        assert_eq!(metadata(), (true, "unchecked".into()));
        assert!(f.store.read_item(ITEM.0, ITEM.1).unwrap().is_some());
        f.store.0.lock().unwrap().unconfirmed_delete = false;
        let again = f.inspect(Groq);
        assert_eq!(run(&again, Delete), None);
        assert!(!metadata().0);
    }

    // Keep: after the store has changed the old key is gone, whatever fails next. The user is
    // told that the change is unconfirmed, and the marker stays so that Remove key does too.
    #[test]
    fn a_failure_after_the_store_changed_is_unconfirmed_and_can_be_tried_again() {
        let id = ProviderId::GroqWhisperTurbo;
        let mut wrong = Vec::new();
        for change in ["remove", "replace"] {
            for event in [
                "metadata",
                "dictation",
                "panic",
                "dictation after the commit",
            ] {
                let f = Fixture::new();
                f.service.save(&f.db, id, "synthetic-1", |_| {}).unwrap();
                let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
                f.service
                    .record_status(&f.db, key.reference(), KeyStatus::Valid, |_| {})
                    .unwrap();
                let action = match change {
                    "remove" => Delete,
                    _ => Replace("synthetic-2".into()),
                };
                let job = f.begin(&f.inspect(Groq), action).unwrap();
                if event == "metadata" {
                    f.sql("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'fixture'); END;");
                }
                let gate = f.gate.clone();
                f.service.polish.observe(move |snapshot| {
                    let verifying = |op: &Operation| op.phase == "verifying";
                    if event == "dictation" && snapshot.operation.as_ref().is_some_and(verifying) {
                        drop(gate.admit(None).unwrap());
                    }
                });
                let done = f.service.run_polish(&f.db, &f.gate, job, |_| match event {
                    "panic" => panic!("fixture"),
                    "dictation after the commit" => drop(f.gate.admit(None).unwrap()),
                    _ => {}
                });
                let error = done.unwrap().error_code;
                let left = f.items().into_values().next();
                let expected = (change == "replace").then(|| "synthetic-2".to_string());
                assert_eq!(left, expected, "{change} {event}: the store did not change");
                // The change and its metadata are both saved, so there is nothing left to doubt.
                let complete = event == "dictation after the commit";
                if error != (!complete).then_some("unconfirmed") {
                    wrong.push((change, event, format!("{error:?}")));
                }
                let marker = f.settings().key_saved(id);
                let committed = complete || event == "panic";
                if marker != (change == "replace" || !committed) {
                    wrong.push((change, event, format!("marker {marker}")));
                }
                if matches!(event, "metadata" | "dictation") {
                    f.sql("DROP TRIGGER IF EXISTS reject_metadata");
                    f.service.polish.observe(|_| {});
                    let found = f.inspect(Groq).presence;
                    let marker = f.settings().key_saved(id);
                    let after = match change {
                        "remove" => (Presence::Missing, false),
                        _ => (Presence::Saved, true),
                    };
                    assert_eq!((found, marker), after, "{change} {event}: the retry");
                    // The answer was about the old key.
                    let status = &f.settings().provider_key_statuses[id.account()];
                    assert_eq!(status, "unchecked", "{change} {event}");
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    // Keep: an inspection or the correction editor can be the first to meet a key another
    // program saved. The saved answer belongs to the old key, so it goes before the new key is
    // offered, and the next transcription must not find it again.
    #[test]
    fn a_key_met_first_by_ai_correction_is_unchecked_for_transcription_too() {
        let id = ProviderId::GroqWhisperTurbo;
        let mut wrong = Vec::new();
        for (address, slot) in [(SPEECH, GroqSlot::Speech), (LEGACY, GroqSlot::Legacy)] {
            for event in [
                "changed",
                "refused and changed",
                "lost and saved again",
                "not verified",
            ] {
                let mut f = Fixture::new();
                f.select(slot);
                let status = |f: &Fixture| {
                    let settings = f.db.read_settings().unwrap().settings;
                    settings.provider_key_statuses[id.account()].clone()
                };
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
                    "changed" => f.outside(address, "synthetic-2"),
                    "refused and changed" => {
                        assert!(key.refuse(|key| answer(key, KeyStatus::Invalid)));
                        f.outside(address, "synthetic-2");
                    }
                    "lost and saved again" => {
                        f.lose(address);
                        // The inspection is the first read since Echo started.
                        f.service = CredentialService::new(f.store.clone());
                        inspected = Presence::Missing;
                    }
                    _ => {
                        let saved = f.inspect(Groq);
                        let denied = f.store.clone();
                        f.store.0.lock().unwrap().before_write =
                            Some(Box::new(move || denied.deny_reads(true)));
                        let failed = f.run(f.begin(&saved, Replace("synthetic-2".into())).unwrap());
                        assert_eq!(failed.error_code, Some("unconfirmed"));
                        f.store.deny_reads(false);
                        if status(&f) != "unchecked" {
                            wrong.push((address, event, "after the save"));
                        }
                    }
                }
                let job = f.begin(&f.entry(Groq), Inspect).unwrap();
                f.service
                    .run_polish(&f.db, &f.gate, job, |update| {
                        let statuses = &update.current.settings.provider_key_statuses;
                        assert_eq!(statuses[id.account()], "unchecked");
                        published.set(published.get() + 1);
                    })
                    .unwrap();
                if f.entry(Groq).presence != inspected {
                    wrong.push((address, event, "in the inspection"));
                }
                if event.ends_with("changed") && (status(&f) != "unchecked" || published.get() != 1)
                {
                    wrong.push((address, event, "after the inspection"));
                }
                if event == "lost and saved again" {
                    // Only an explicit look may adopt a key that Echo had recorded as gone.
                    f.outside(address, "synthetic-2");
                    assert!(f.service.resolve(&f.db, id, |_| {}).is_err());
                    f.inspect(Groq);
                }
                let key = f.service.resolve(&f.db, id, |_| {}).unwrap();
                assert_eq!(key.as_str(), "synthetic-2");
                if status(&f) != "unchecked" {
                    wrong.push((address, event, "after the next read"));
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
        let invalid = f.inspect(Anthropic);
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
        let unstable = f.run(f.begin(&f.entry(Anthropic), Inspect).unwrap());
        assert_eq!(unstable.error_code, Some("identity_changed"));
        assert_eq!(f.entry(Anthropic).presence, Presence::Unknown);
        let current = f.inspect(Anthropic);
        f.store.0.lock().unwrap().lose_write = true;
        let failed = f.run(f.begin(&current, Replace("replacement".into())).unwrap());
        assert_eq!(failed.error_code, Some("unconfirmed"));
        assert_eq!(f.entry(Anthropic).presence, Presence::Unavailable);
        assert!(f.begin(&current, Delete).is_err());
        f.store.0.lock().unwrap().fail_delete = true;
        let failed = f.run(f.begin(&f.inspect(Anthropic), Delete).unwrap());
        assert_eq!(failed.error_code, Some("io_failed"));
        assert!(f.begin(&f.entry(Anthropic), Delete).is_err());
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
            let entry = f.inspect(Groq);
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
                        // The key was written before the dictation started.
                        "verify" => Some("unconfirmed"),
                        _ => Some("busy"),
                    }
                );
                assert_eq!(
                    f.store.calls().contains(&"write"),
                    matches!(case, "commit" | "verify")
                );
                assert_eq!(
                    f.entry(Groq).presence,
                    match case {
                        "commit" => Presence::Saved,
                        "verify" => Presence::Unavailable,
                        _ => Presence::Unknown,
                    }
                );
                assert_eq!(f.gate.epoch(), 0);
                assert!(f.gate.reserve_polish_setup().is_ok());
            });
        }
    }

    #[test]
    fn writers_revoke_even_when_metadata_fails_or_inspection_is_in_flight() {
        let f = Fixture::new();
        let id = ProviderId::GroqWhisperTurbo;
        f.service.save(&f.db, id, "synthetic", |_| {}).unwrap();
        let prior = f.inspect(Groq);
        let (wait, release) = pause(&f.store, true);
        std::thread::scope(|scope| {
            let worker =
                scope.spawn(|| f.service.save(&f.db, id, "replacement", |_| unreachable!()));
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let row = f.entry(Groq);
            assert_ne!(prior.generation, row.generation);
            assert_eq!(f.begin(&row, Inspect).err(), Some("busy"));
            release.send(()).unwrap();
            worker.join().unwrap().unwrap();
        });
        let (wait, release) = pause(&f.store, false);
        let job = f.begin(&f.entry(Groq), Inspect).unwrap();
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
        // A refused key can be inspected, replaced and removed. Only its use is refused.
        let invalid = f.inspect(Groq);
        assert_eq!(invalid.presence, Presence::Invalid);
        assert_eq!(f.store.calls(), ["construct", "read"].repeat(2));
        rusqlite::Connection::open(f._dir.path().join("settings.sqlite3")).unwrap()
            .execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'fixture'); END;").unwrap();
        let removed = f.service.remove(&f.db, id, |_| unreachable!());
        assert_eq!(removed, Ok(DeleteOutcome::Unconfirmed));
        assert_ne!(f.entry(Groq).generation, invalid.generation);
        assert_eq!(f.entry(Groq).presence, Presence::Unavailable);
    }
}
