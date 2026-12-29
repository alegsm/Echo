use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const MAX_ACTIVE_JOBS: usize = 6;
const MAX_TOMBSTONES: usize = 32;
const TOMBSTONE_TTL: Duration = Duration::from_secs(60);
const INTENT_ID_LIMIT: usize = 128;

use super::dictation::{
    ActiveJob, FrozenJobSettings, JobRequest, SttJobError, SttJobErrorCode, SttJobStage,
};
use delivery::DeliveryRegistry;
pub(crate) use delivery::{AttemptProof, DeliveryClaim};

mod delivery;

/// Answers whether nobody has started a newer recording since. It takes no lock.
pub(crate) type Newest = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct TranscriptionJobs {
    inner: Arc<Mutex<JobRegistry>>,
    provider_capacity: Arc<ProviderCapacity>,
    repair_capacity: Arc<ProviderCapacity>,
}

struct ProviderCapacity {
    returned: tauri::async_runtime::Sender<()>,
    available: tauri::async_runtime::Mutex<tauri::async_runtime::Receiver<()>>,
}

impl ProviderCapacity {
    fn new(size: usize) -> Self {
        let (returned, available) = tauri::async_runtime::channel(size);
        for _ in 0..size {
            returned
                .try_send(())
                .expect("new capacity channel is empty");
        }
        Self {
            returned,
            available: tauri::async_runtime::Mutex::new(available),
        }
    }
}

impl Default for TranscriptionJobs {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            provider_capacity: Arc::new(ProviderCapacity::new(MAX_ACTIVE_JOBS)),
            repair_capacity: Arc::new(ProviderCapacity::new(1)),
        }
    }
}

/// Owned by the request future until it exits, including after cancellation.
pub(crate) struct ProviderPermit(Arc<ProviderCapacity>);

impl Drop for ProviderPermit {
    fn drop(&mut self) {
        let _ = self.0.returned.try_send(());
    }
}

/// How often in a row the session that moved a counter last has moved it. Echo names every session
/// itself and only once, while the overlay may use an intent again.
#[derive(Default)]
pub(crate) struct LastSteps {
    session_id: String,
    steps: u64,
}

impl LastSteps {
    pub(crate) fn note(&mut self, session_id: &str) {
        if self.session_id != session_id {
            *self = Self {
                session_id: session_id.to_owned(),
                steps: 0,
            };
        }
        self.steps += 1;
    }

    /// `total` without the last steps if those are of the session `own`. So its own steps never
    /// change the answer, and a step of any other session raises it for good. A capture that has no
    /// session yet has done nothing.
    pub(crate) fn others(&self, own: Option<&str>, total: u64) -> u64 {
        let is_own = own == Some(self.session_id.as_str());
        total - if is_own { self.steps } else { 0 }
    }
}

#[derive(Default)]
struct JobRegistry {
    next_sequence: u64,
    last: LastSteps,
    active: HashMap<JobKey, JobEntry>,
    tombstones: HashMap<JobKey, Instant>,
    deliveries: DeliveryRegistry,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct JobKey {
    owner: String,
    intent_id: String,
}

struct JobEntry {
    active: ActiveJob,
    canceled: bool,
    /// Set while a newer recording ends this one.
    newest: Option<Newest>,
    polish: Option<tokio::sync::oneshot::Sender<()>>,
}

impl JobEntry {
    fn is_canceled(&self) -> bool {
        self.canceled || self.newest.as_ref().is_some_and(|newest| !newest())
    }
}

impl TranscriptionJobs {
    pub(crate) fn idle_sequence(&self, dormant: &[(&str, &str)]) -> Option<u64> {
        let registry = self.inner.try_lock().ok()?;
        registry
            .is_idle(dormant, None)
            .then_some(registry.next_sequence)
    }

    /// Like `idle_sequence`, as if the session `own` never had a job. That job may still use the registry while
    /// it ends, so this waits for the lock.
    pub(crate) fn idle_sequence_beside(
        &self,
        dormant: &[(&str, &str)],
        own: Option<&str>,
    ) -> Option<u64> {
        let registry = self.lock().ok()?;
        registry
            .is_idle(dormant, own)
            .then(|| registry.last.others(own, registry.next_sequence))
    }

    /// Acquire before a provider permit so queued repairs consume no request capacity.
    pub(crate) async fn repair_slot(&self) -> ProviderPermit {
        self.repair_capacity.available.lock().await.recv().await;
        ProviderPermit(Arc::clone(&self.repair_capacity))
    }

    pub(crate) async fn provider_permit(&self) -> ProviderPermit {
        self.provider_capacity.available.lock().await.recv().await;
        ProviderPermit(Arc::clone(&self.provider_capacity))
    }

    pub(crate) fn can_recover(&self, request: &JobRequest) -> bool {
        let Ok(mut registry) = self.lock() else {
            return false;
        };
        registry.reap();
        let key = JobKey::from_request(request);
        match registry.active.get(&key) {
            Some(entry) => {
                !entry.canceled && entry.active.request.artifact_id == request.artifact_id
            }
            None => {
                registry.active.len() < MAX_ACTIVE_JOBS && !registry.tombstones.contains_key(&key)
            }
        }
    }

    pub fn admit_initial(
        &self,
        request: JobRequest,
        settings: FrozenJobSettings,
    ) -> Result<ActiveJob, SttJobError> {
        validate_request(&request)?;
        let mut registry = self.lock()?;
        registry.reap();
        registry.admit(request, settings)
    }

    // Called only while claiming a live, single-use native recovery entry.
    pub(crate) fn claim_local(&self, request: &JobRequest) -> Result<(), SttJobError> {
        let mut registry = self.lock()?;
        let key = JobKey::from_request(request);
        if registry.active.contains_key(&key) {
            return Err(SttJobError::invalid());
        }
        registry.tombstones.remove(&key);
        Ok(())
    }

    pub fn cancel(
        &self,
        owner: &str,
        session_id: &str,
        intent_id: &str,
    ) -> Result<Option<u64>, SttJobError> {
        validate_identifier(owner)?;
        validate_identifier(session_id)?;
        validate_identifier(intent_id)?;
        let mut registry = self.lock()?;
        registry.reap();
        let key = JobKey::new(owner, intent_id);
        registry.deliveries.revoke(owner, intent_id, session_id);
        if let Some(job) = registry.active.get_mut(&key) {
            if job.active.request.session_id != session_id {
                return Err(SttJobError::invalid());
            }
            job.canceled = true;
            job.polish.take();
            return Ok(Some(job.active.job_sequence));
        }
        registry.add_tombstone(key);
        Ok(None)
    }

    pub fn is_cancelled(&self, job: &ActiveJob) -> Result<bool, SttJobError> {
        let registry = self.lock()?;
        Ok(registry
            .active
            .get(&JobKey::from_request(&job.request))
            .is_none_or(|entry| {
                entry.is_canceled() || entry.active.job_sequence != job.job_sequence
            }))
    }

    /// Ends this job and its delivery once `newest` answers false.
    pub(crate) fn only_while_newest(&self, job: &ActiveJob, newest: Newest) {
        self.set_newest(job, Some(newest));
    }

    /// The local model finishes this job, so a newer recording leaves it alone.
    pub(crate) fn outlive_newer(&self, job: &ActiveJob) {
        self.set_newest(job, None);
    }

    fn set_newest(&self, job: &ActiveJob, newest: Option<Newest>) {
        let Ok(mut registry) = self.lock() else {
            return;
        };
        let entry = registry.active.get_mut(&JobKey::from_request(&job.request));
        if let Some(entry) = entry.filter(|e| e.active.job_sequence == job.job_sequence) {
            entry.newest = newest;
        }
    }

    /// Withdraws every delivery, a claimed one too, that a newer recording has ended.
    pub(crate) fn revoke_superseded(&self) {
        if let Ok(mut registry) = self.lock() {
            registry.reap();
        }
    }

    // Owner cancellation can arrive without a segment notification. Dropping
    // this sender wakes the release future even during a blocked OS read.
    pub(crate) fn watch_polish(
        &self,
        job: &ActiveJob,
    ) -> Result<tokio::sync::oneshot::Receiver<()>, SttJobError> {
        let mut registry = self.lock()?;
        let entry = registry
            .active
            .get_mut(&JobKey::from_request(&job.request))
            .filter(|entry| !entry.is_canceled() && entry.active.job_sequence == job.job_sequence)
            .ok_or_else(job_canceled)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        entry.polish = Some(tx);
        Ok(rx)
    }

    // Called with the segment lock held. Only the in-memory credential
    // and selection checks may run inside this dispatch fence.
    pub(crate) fn polish_if_live(&self, job: &ActiveJob, check: &dyn Fn() -> bool) -> bool {
        let Ok(registry) = self.lock() else {
            return false;
        };
        registry
            .active
            .get(&JobKey::from_request(&job.request))
            .is_some_and(|entry| {
                !entry.is_canceled() && entry.active.job_sequence == job.job_sequence && check()
            })
    }

    pub(crate) fn publish_if_live(&self, job: &ActiveJob, publish: impl FnOnce()) {
        // The caller holds the segment state until publication returns. Never hold
        // the registry across a callback, which can synchronously cancel this job.
        if matches!(self.is_cancelled(job), Ok(false)) {
            publish();
        }
    }

    pub fn complete_success(&self, job: &ActiveJob) -> Result<bool, SttJobError> {
        let mut registry = self.lock()?;
        let key = JobKey::from_request(&job.request);
        let removed = registry.remove_matching(&key, job);
        if removed.is_some() {
            registry.add_tombstone(key);
        }
        Ok(removed.is_some_and(|entry| !entry.is_canceled()))
    }

    pub fn complete_failure(&self, job: &ActiveJob) -> Result<bool, SttJobError> {
        let mut registry = self.lock()?;
        let key = JobKey::from_request(&job.request);
        let Some(entry) = registry.remove_matching(&key, job) else {
            return Ok(false);
        };
        registry.add_tombstone(key);
        if entry.is_canceled() {
            return Ok(false);
        }
        Ok(true)
    }

    pub fn cancel_owner(&self, owner: &str) -> Result<usize, SttJobError> {
        validate_identifier(owner)?;
        let mut registry = self.lock()?;
        let mut canceled = 0;
        for (key, entry) in &mut registry.active {
            if key.owner == owner && !entry.canceled {
                entry.canceled = true;
                entry.polish.take();
                canceled += 1;
            }
        }
        registry.deliveries.remove_owner(owner);
        Ok(canceled)
    }

    pub(crate) fn claim_delivery(
        &self,
        owner: &str,
        proof: &AttemptProof,
        text: &str,
        policy: (bool, bool),
    ) -> Option<DeliveryClaim> {
        let mut registry = self.lock().ok()?;
        registry.reap();
        registry.deliveries.claim(owner, proof, text, policy)
    }

    pub(crate) fn commit_transcript(
        &self,
        job: &ActiveJob,
        record: &mut crate::storage::TranscriptRecord,
        edit: Option<super::polish::Edit>,
        choices: super::dictation::corrections::Choices,
        allow_delivery: bool,
        write: impl FnOnce(
            crate::storage::TranscriptRecord,
        ) -> crate::storage::StorageResult<crate::storage::HistoryMutation>,
    ) -> Result<
        (
            crate::storage::StorageResult<crate::storage::HistoryMutation>,
            super::dictation::corrections::Chosen,
        ),
        SttJobError,
    > {
        let mut registry = self.lock()?;
        let key = JobKey::from_request(&job.request);
        let entry = registry
            .active
            .get(&key)
            .filter(|e| e.active.job_sequence == job.job_sequence)
            .ok_or_else(job_canceled)?;
        if entry.is_canceled() {
            registry.active.remove(&key);
            registry.add_tombstone(key);
            return Err(job_canceled());
        }
        // An answer counts only under the permission that this recording froze, whether or not it
        // changes the text.
        let hosted = choices.hosted.filter(|answer| {
            let correction = job.settings.correction.as_ref();
            correction.is_some_and(|correction| {
                correction.ready.activation() == Some(answer.activation)
                    && !correction.ready.revoked()
            })
        });
        let edit = edit.filter(|_| choices.hosted.is_none() || hosted.is_some());
        let chosen = if let Some(text) = edit.and_then(super::polish::Edit::into_live_text) {
            record.text = text;
            (choices.polished, hosted)
        } else {
            (choices.original, hosted.filter(|answer| !answer.is_changed))
        };
        // Storage has already been acquired. The write is now committed to
        // run, but cancellation during I/O can still prevent delivery.
        drop(registry);
        let result = write(record.clone());
        let mut registry = self.lock()?;
        let entry = registry
            .remove_matching(&key, job)
            .ok_or_else(job_canceled)?;
        registry.add_tombstone(key);
        let (marks, hosted) = chosen;
        if allow_delivery && !entry.is_canceled() {
            let revision = result
                .as_ref()
                .ok()
                .and_then(|m| m.transcript.as_ref())
                .map(|t| t.revision);
            registry
                .deliveries
                .authorize(job, &record.id, &record.text, revision, entry.newest);
            return Ok((result, (marks, hosted)));
        }
        // Without a delivery there is no answer to show, and nothing marks what it changed.
        let is_changed = hosted.is_some_and(|answer| answer.is_changed);
        Ok((result, (marks.filter(|_| !is_changed), None)))
    }

    #[cfg(test)]
    pub fn authorize_delivery(
        &self,
        job: &ActiveJob,
        transcript_id: &str,
        record_revision: u64,
    ) -> Result<(), SttJobError> {
        validate_identifier(transcript_id)?;
        let mut registry = self.lock()?;
        registry.reap();
        registry
            .deliveries
            .authorize(job, transcript_id, "", Some(record_revision), None);
        Ok(())
    }

    pub fn delivery_revision(
        &self,
        owner: &str,
        session_id: &str,
        intent_id: &str,
        transcript_id: &str,
    ) -> Result<u64, SttJobError> {
        for value in [owner, session_id, intent_id, transcript_id] {
            validate_identifier(value)?;
        }
        let mut registry = self.lock()?;
        registry.reap();
        let proof = registry
            .deliveries
            .revision(owner, intent_id, session_id, transcript_id)
            .ok_or_else(SttJobError::invalid)?;
        Ok(proof)
    }

    pub fn complete_delivery(&self, owner: &str, intent_id: &str) -> Result<(), SttJobError> {
        validate_identifier(owner)?;
        validate_identifier(intent_id)?;
        self.lock()?.deliveries.complete(owner, intent_id);
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, JobRegistry>, SttJobError> {
        self.inner.lock().map_err(|_| {
            SttJobError::new(
                SttJobErrorCode::ProviderFailed,
                SttJobStage::Provider,
                true,
                "Transcription job state is unavailable.",
            )
        })
    }
}

impl JobRegistry {
    fn is_idle(&self, dormant: &[(&str, &str)], own: Option<&str>) -> bool {
        let is_exempt = |request: &JobRequest| {
            dormant.contains(&(request.intent_id.as_str(), request.session_id.as_str()))
                || own == Some(request.session_id.as_str())
        };
        !self.deliveries.pending()
            && (self.active.values()).all(|entry| is_exempt(&entry.active.request))
    }

    fn admit(
        &mut self,
        request: JobRequest,
        settings: FrozenJobSettings,
    ) -> Result<ActiveJob, SttJobError> {
        let key = JobKey::from_request(&request);
        if self.tombstones.contains_key(&key) {
            return Err(job_canceled());
        }
        if self.active.len() >= MAX_ACTIVE_JOBS {
            return Err(too_many_jobs());
        }
        if self.active.contains_key(&key) {
            return Err(SttJobError::invalid());
        }
        self.next_sequence = self.next_sequence.saturating_add(1);
        self.last.note(&request.session_id);
        let active = ActiveJob {
            job_sequence: self.next_sequence,
            request,
            settings,
        };
        self.active.insert(
            key,
            JobEntry {
                active: active.clone(),
                canceled: false,
                newest: None,
                polish: None,
            },
        );
        Ok(active)
    }

    fn add_tombstone(&mut self, key: JobKey) {
        trim_oldest(&mut self.tombstones, MAX_TOMBSTONES);
        self.tombstones.insert(key, Instant::now() + TOMBSTONE_TTL);
    }

    fn reap(&mut self) {
        let now = Instant::now();
        self.tombstones.retain(|_, expires_at| *expires_at > now);
        self.deliveries.reap(now);
    }

    fn remove_matching(&mut self, key: &JobKey, job: &ActiveJob) -> Option<JobEntry> {
        let matches = self
            .active
            .get(key)
            .is_some_and(|entry| entry.active.job_sequence == job.job_sequence);
        matches.then(|| self.active.remove(key)).flatten()
    }
}

impl JobKey {
    fn new(owner: &str, intent_id: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            intent_id: intent_id.to_owned(),
        }
    }

    fn from_request(request: &JobRequest) -> Self {
        Self::new(&request.owner, &request.intent_id)
    }
}

fn trim_oldest(entries: &mut HashMap<JobKey, Instant>, limit: usize) {
    if entries.len() < limit {
        return;
    }
    if let Some(oldest) = entries
        .iter()
        .min_by_key(|(_, expires_at)| **expires_at)
        .map(|(key, _)| key.clone())
    {
        entries.remove(&oldest);
    }
}

fn validate_request(request: &JobRequest) -> Result<(), SttJobError> {
    validate_identifier(&request.owner)?;
    validate_identifier(&request.artifact_id)?;
    validate_identifier(&request.session_id)?;
    validate_identifier(&request.intent_id)?;
    validate_identifier(&request.artifact_intent_id)
}

fn validate_identifier(value: &str) -> Result<(), SttJobError> {
    let valid = !value.trim().is_empty() && value.len() <= INTENT_ID_LIMIT;
    valid.then_some(()).ok_or_else(SttJobError::invalid)
}

pub(crate) const fn too_many_jobs() -> SttJobError {
    SttJobError::new(
        SttJobErrorCode::TooManyJobs,
        SttJobStage::Provider,
        true,
        "Too many transcription jobs are already running.",
    )
}

pub(crate) const fn job_canceled() -> SttJobError {
    SttJobError::new(
        SttJobErrorCode::JobCanceled,
        SttJobStage::Provider,
        false,
        "Transcription was canceled.",
    )
}

#[cfg(test)]
#[path = "transcription_jobs_tests.rs"]
mod tests;
