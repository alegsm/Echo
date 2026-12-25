use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::audio::{CaptureErrorCode, CaptureEvent, CapturePhase};
use crate::storage::PersistedSettings;
#[path = "runtime_types.rs"]
mod types;
pub use types::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeError {
    LockUnavailable,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Desktop runtime state is unavailable.")
    }
}

impl std::error::Error for RuntimeError {}

/// Whether work that an update install must wait for is running, and when it last ended.
#[cfg_attr(not(echo_update_install), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activity {
    Running,
    /// Nothing is running. Holds when the last work ended, or `None` if none ran.
    Quiet(Option<Instant>),
}

struct RuntimeInner {
    sequence: u64,
    native_modifier_available: Option<bool>,
    settings_revision: Option<u64>,
    settings: PersistedSettings,
    capture_phase: CapturePhase,
    voice_isolation_active: bool,
    capture_intent_id: Option<String>,
    capture_overlaps_older_job: bool,
    recopy_cancel_intent_id: Option<String>,
    newest_capture_intent_id: Option<String>,
    /// The live capture that has not claimed the outcome yet, and its job once that runs.
    live_capture: Option<(String, Option<u64>)>,
    superseded_jobs: BTreeSet<u64>,
    interrupted: usize,
    active_jobs: BTreeSet<u64>,
    newest_started_job_sequence: u64,
    settled_state: EchoState,
    last_error: Option<EchoErrorCode>,
    last_transcript: Option<TranscriptRecord>,
    last_transcript_record_revision: Option<u64>,
    last_transcript_job_sequence: u64,
    capture_job_floor: u64,
    work_ended_at: Option<Instant>,
}

#[derive(Clone)]
pub struct EchoRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
}

impl Default for EchoRuntime {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RuntimeInner {
                sequence: 0,
                native_modifier_available: None,
                settings_revision: None,
                settings: PersistedSettings::default(),
                capture_phase: CapturePhase::Idle,
                voice_isolation_active: false,
                capture_intent_id: None,
                capture_overlaps_older_job: false,
                recopy_cancel_intent_id: None,
                newest_capture_intent_id: None,
                live_capture: None,
                superseded_jobs: BTreeSet::new(),
                interrupted: 0,
                active_jobs: BTreeSet::new(),
                newest_started_job_sequence: 0,
                settled_state: EchoState::Idle,
                last_error: None,
                last_transcript: None,
                last_transcript_record_revision: None,
                last_transcript_job_sequence: 0,
                capture_job_floor: 0,
                work_ended_at: None,
            })),
        }
    }
}

pub(crate) struct PendingInterruption(EchoRuntime);

impl Drop for PendingInterruption {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.0.lock() {
            inner.interrupted -= 1;
            inner.work_ended_at = Some(Instant::now());
        }
    }
}

impl EchoRuntime {
    pub(crate) fn hold_interruption(&self) -> Result<PendingInterruption, RuntimeError> {
        self.lock()?.interrupted += 1;
        Ok(PendingInterruption(self.clone()))
    }

    pub(crate) fn detailed_logging(&self) -> bool {
        self.lock().is_ok_and(|inner| {
            inner.settings_revision.is_some() && inner.settings.debug_logging_enabled
        })
    }

    pub fn desktop_snapshot(&self) -> Result<DesktopStateEnvelope, RuntimeError> {
        let inner = self.lock()?;
        Ok(inner.envelope())
    }

    pub fn set_native_modifier_available(
        &self,
        available: bool,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        inner.native_modifier_available = Some(available);
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn apply_capture_event(
        &self,
        event: &CaptureEvent,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        if event.intent_id.is_some() {
            if event.intent_id != inner.capture_intent_id {
                inner.capture_overlaps_older_job = !inner.active_jobs.is_empty();
            }
            inner.capture_intent_id = event.intent_id.clone();
        }
        if matches!(event.outcome, "segment_closed" | "artifact_created") {
            if let Some(intent) = inner.capture_intent_id.clone() {
                inner.claim_capture(&intent);
            }
        }
        let preserve_job_outcome = inner.capture_overlaps_older_job
            && inner.capture_intent_id != inner.newest_capture_intent_id
            && matches!(
                event.error,
                Some(CaptureErrorCode::CaptureCancelled | CaptureErrorCode::RecordingTooShort)
            );
        // Matched by the capture's intent, not the event's: a cancel during start is
        // reported by an event that may carry no intent id.
        let is_marked_capture = inner.capture_intent_id.is_some()
            && inner.capture_intent_id == inner.recopy_cancel_intent_id;
        let is_recopy_cancel =
            is_marked_capture && event.error == Some(CaptureErrorCode::CaptureCancelled);
        if inner.capture_phase != CapturePhase::Idle && event.phase == CapturePhase::Idle {
            inner.work_ended_at = Some(Instant::now());
        }
        inner.capture_phase = event.phase;
        inner.voice_isolation_active = event.voice_isolation_active;
        if event.phase == CapturePhase::Idle && event.outcome != "stop_requested" {
            if is_marked_capture {
                inner.recopy_cancel_intent_id = None;
            }
            inner.capture_intent_id = None;
        }
        if let Some(error) = event
            .error
            .filter(|_| !preserve_job_outcome && !is_recopy_cancel)
        {
            inner.last_error = Some(capture_error(error));
            inner.settled_state = EchoState::Error;
        } else if is_recopy_cancel && !preserve_job_outcome && event.phase == CapturePhase::Idle {
            // Settles like a cancelled job. Without this the snapshot would fall back to the
            // outcome of the delivery that opened the re-copy window (`done`, or `error` for a
            // warning), which reads as feedback for the cancelled tap. An older job's outcome
            // that `preserve_job_outcome` protects stays.
            inner.settled_state = EchoState::Idle;
            inner.last_error = None;
        } else if event.phase != CapturePhase::Idle {
            inner.last_error = None;
        }
        inner.advance();
        Ok(inner.envelope())
    }

    /// Whether Hosted has no usable model, or `None` until the committed settings are loaded.
    pub(crate) fn needs_hosted_model(&self) -> Option<bool> {
        let inner = self.lock().ok()?;
        inner.settings_revision?;
        Some(inner.settings.needs_hosted_model())
    }

    /// Refuses a capture while Hosted has no usable model. Reads the committed settings held in
    /// memory, so a key released right after this still finds the capture it must cancel.
    pub(crate) fn refuse_unchosen_model(&self) -> Option<DesktopStateEnvelope> {
        let mut inner = self.lock().ok()?;
        if !inner.settings.needs_hosted_model() {
            return None;
        }
        inner.last_error = Some(EchoErrorCode::HostedModelRequired);
        inner.settled_state = EchoState::Error;
        inner.advance();
        Some(inner.envelope())
    }

    /// Marks the capture a re-copy double tap is about to cancel, so that cancel settles with
    /// no error. One mark exists at a time; the capture reaching idle spends it.
    pub fn mark_recopy_cancel(&self, intent_id: &str) -> Result<(), RuntimeError> {
        self.lock()?.recopy_cancel_intent_id = Some(intent_id.to_owned());
        Ok(())
    }

    /// Returns true if the terminal capture event had not spent the mark.
    pub fn clear_recopy_cancel(&self, intent_id: &str) -> Result<bool, RuntimeError> {
        let mut inner = self.lock()?;
        Ok(inner
            .recopy_cancel_intent_id
            .take_if(|id| id == intent_id)
            .is_some())
    }

    /// Announces a capture whose job starts with it. Like a recorded one it claims the outcome
    /// only once there is something to transcribe, so an accidental tap leaves an older job's.
    pub(crate) fn live_capture_began(&self, intent_id: &str) -> Result<(), RuntimeError> {
        self.lock()?.live_capture = Some((intent_id.to_owned(), None));
        Ok(())
    }

    pub fn job_started_for_capture(
        &self,
        job_sequence: u64,
        intent_id: &str,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        let live = inner.live_capture.as_mut();
        if let Some((_, job)) = live.filter(|(live, _)| live == intent_id) {
            *job = Some(job_sequence);
            inner.active_jobs.insert(job_sequence);
            inner.advance();
            return Ok(inner.envelope());
        }
        if inner.capture_intent_id.as_deref() == Some(intent_id) {
            inner.claim_capture(intent_id);
        } else if inner.capture_intent_id.is_some() {
            inner.capture_overlaps_older_job = true;
        }
        inner.active_jobs.insert(job_sequence);
        let superseded = inner
            .newest_capture_intent_id
            .as_deref()
            .is_some_and(|newest| intent_id != newest);
        if superseded {
            inner.superseded_jobs.insert(job_sequence);
        }
        if !superseded && job_sequence >= inner.newest_started_job_sequence {
            inner.newest_started_job_sequence = job_sequence;
            inner.last_error = None;
        }
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn job_failed(
        &self,
        job_sequence: u64,
        error: EchoErrorCode,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        inner.settle_job(job_sequence);
        if inner.owns_settled_outcome(job_sequence) {
            inner.last_error = Some(error);
            inner.settled_state = EchoState::Error;
        }
        inner.superseded_jobs.remove(&job_sequence);
        inner.advance();
        Ok(inner.envelope())
    }

    // A History-only result must not replace the last deliverable transcript
    // used by Copy and the double-tap gesture.
    pub(crate) fn recovered_to_history(
        &self,
        job_sequence: u64,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        inner.settle_job(job_sequence);
        if inner.owns_settled_outcome(job_sequence) {
            inner.last_error = None;
            inner.settled_state = EchoState::Idle;
        }
        inner.superseded_jobs.remove(&job_sequence);
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn job_completed(
        &self,
        job_sequence: u64,
        transcript: TranscriptRecord,
        record_revision: Option<u64>,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        self.finish_job(job_sequence, transcript, record_revision, None)
    }

    pub fn job_completed_with_warning(
        &self,
        job_sequence: u64,
        transcript: TranscriptRecord,
        record_revision: Option<u64>,
        warning: EchoErrorCode,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        self.finish_job(job_sequence, transcript, record_revision, Some(warning))
    }

    fn finish_job(
        &self,
        job_sequence: u64,
        transcript: TranscriptRecord,
        record_revision: Option<u64>,
        warning: Option<EchoErrorCode>,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        inner.settle_job(job_sequence);
        if job_sequence >= inner.last_transcript_job_sequence
            && job_sequence >= inner.capture_job_floor
            && !inner.superseded_jobs.contains(&job_sequence)
        {
            inner.last_transcript_job_sequence = job_sequence;
            inner.last_transcript = Some(transcript.clone());
            inner.last_transcript_record_revision = record_revision;
        }
        if inner.owns_settled_outcome(job_sequence) {
            inner.last_error = warning;
            inner.settled_state = if warning.is_some() {
                EchoState::Error
            } else {
                EchoState::Done
            };
        }
        inner.superseded_jobs.remove(&job_sequence);
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn job_cancelled(&self, job_sequence: u64) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        inner.settle_job(job_sequence);
        if inner.owns_settled_outcome(job_sequence) {
            inner.settled_state = EchoState::Idle;
            inner.last_error = None;
        }
        inner.superseded_jobs.remove(&job_sequence);
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn replace_persisted_settings(
        &self,
        revision: u64,
        settings: &PersistedSettings,
    ) -> Result<DesktopStateEnvelope, RuntimeError> {
        let mut inner = self.lock()?;
        if inner
            .settings_revision
            .is_some_and(|current| revision <= current)
        {
            return Ok(inner.envelope());
        }
        inner.settings_revision = Some(revision);
        inner.settings = settings.clone();
        // Choosing a model answers the refusal.
        if inner.last_error == Some(EchoErrorCode::HostedModelRequired)
            && !settings.needs_hosted_model()
        {
            inner.last_error = None;
            inner.settled_state = EchoState::Idle;
        }
        inner.advance();
        Ok(inner.envelope())
    }

    pub fn replace_last_transcript_if_current(
        &self,
        record_revision: u64,
        transcript: TranscriptRecord,
    ) -> Result<Option<DesktopStateEnvelope>, RuntimeError> {
        let mut inner = self.lock()?;
        let is_current = inner
            .last_transcript
            .as_ref()
            .is_some_and(|current| current.id == transcript.id);
        if !is_current {
            return Ok(None);
        }
        if inner
            .last_transcript_record_revision
            .is_some_and(|current| record_revision <= current)
        {
            return Ok(None);
        }
        inner.last_transcript = Some(transcript);
        inner.last_transcript_record_revision = Some(record_revision);
        inner.advance();
        Ok(Some(inner.envelope()))
    }

    pub fn clear_last_transcript_if_current(
        &self,
        transcript_id: &str,
    ) -> Result<Option<DesktopStateEnvelope>, RuntimeError> {
        let mut inner = self.lock()?;
        let is_current = inner
            .last_transcript
            .as_ref()
            .is_some_and(|current| current.id == transcript_id);
        if !is_current {
            return Ok(None);
        }
        inner.last_transcript = None;
        inner.last_transcript_record_revision = None;
        inner.advance();
        Ok(Some(inner.envelope()))
    }

    /// The committed "Keep Echo running when the dashboard closes" setting.
    pub fn run_in_background(&self) -> Result<bool, RuntimeError> {
        Ok(self.lock()?.settings.run_in_background)
    }

    /// Whether the user has yet to accept the move from Scribe v2 to Scribe v3.
    pub fn moved_from_scribe_v2(&self) -> Result<bool, RuntimeError> {
        Ok(self.lock()?.settings.moved_from_scribe_v2)
    }

    /// The committed "Start Echo at login" setting.
    pub fn launch_at_login(&self) -> Result<bool, RuntimeError> {
        Ok(self.lock()?.settings.launch_at_login)
    }

    /// Capture phases other than Idle and active jobs are running work; the time is
    /// recorded natively when a capture returns to Idle and when a job settles.
    #[cfg_attr(not(echo_update_install), allow(dead_code))]
    pub fn activity(&self) -> Result<Activity, RuntimeError> {
        let inner = self.lock()?;
        if inner.interrupted != 0
            || inner.capture_phase != CapturePhase::Idle
            || !inner.active_jobs.is_empty()
        {
            return Ok(Activity::Running);
        }
        Ok(Activity::Quiet(inner.work_ended_at))
    }

    /// Poisons the state lock so tests can prove callers degrade safely when it is unavailable.
    #[cfg(test)]
    pub(crate) fn poison_lock(&self) {
        let runtime = self.clone();
        let _ = std::thread::spawn(move || {
            let _guard = runtime.inner.lock();
            panic!("poisoning the runtime lock for a test");
        })
        .join();
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, RuntimeInner>, RuntimeError> {
        self.inner.lock().map_err(|_| RuntimeError::LockUnavailable)
    }
}

impl RuntimeInner {
    fn settle_job(&mut self, job_sequence: u64) {
        if self.active_jobs.remove(&job_sequence) {
            self.work_ended_at = Some(Instant::now());
        }
    }

    fn claim_capture(&mut self, intent_id: &str) {
        if self.newest_capture_intent_id.as_deref() != Some(intent_id) {
            self.capture_job_floor = self.newest_started_job_sequence.saturating_add(1);
            self.newest_capture_intent_id = Some(intent_id.to_owned());
            self.superseded_jobs
                .extend(self.active_jobs.iter().copied());
            let live = self.live_capture.take_if(|(live, _)| live == intent_id);
            if let Some((_, Some(job))) = live {
                // It has run since the capture began. Every other job is of an older capture,
                // also one that started, and maybe ended, after it.
                self.superseded_jobs.remove(&job);
                self.newest_started_job_sequence = job;
                self.capture_job_floor = job;
                self.last_transcript_job_sequence = self.last_transcript_job_sequence.min(job);
                // As where the job of a recorded one starts: an older job may just have failed.
                self.last_error = None;
            }
        }
    }

    fn owns_settled_outcome(&self, job_sequence: u64) -> bool {
        job_sequence == self.newest_started_job_sequence
            && job_sequence >= self.capture_job_floor
            && !self.superseded_jobs.contains(&job_sequence)
    }

    fn advance(&mut self) {
        self.sequence = self.sequence.saturating_add(1);
    }

    fn envelope(&self) -> DesktopStateEnvelope {
        DesktopStateEnvelope {
            sequence: self.sequence,
            snapshot: self.snapshot(),
        }
    }

    fn snapshot(&self) -> EchoSnapshot {
        EchoSnapshot {
            voice_isolation_active: self.voice_isolation_active,
            mode: "desktop",
            native_modifier_available: self.native_modifier_available,
            state: self.display_state(),
            transcription_source: self.settings.transcription_source,
            local_model: self.settings.local_model,
            apple_speech_locale: self.settings.apple_speech_locale.clone(),
            active_provider_id: self.settings.provider_id.clone(),
            live: self.settings.runs_live(crate::storage::PLATFORM),
            active_shortcut: self.settings.push_to_talk_shortcut.clone(),
            last_error: self.last_error,
            last_transcript: self.last_transcript.clone(),
        }
    }

    fn display_state(&self) -> EchoState {
        match self.capture_phase {
            CapturePhase::PermissionPending
            | CapturePhase::Opening
            | CapturePhase::WaitingForFirstCallback => EchoState::RequestingMicrophone,
            CapturePhase::Recording => EchoState::Recording,
            CapturePhase::Stopping => EchoState::Stopping,
            CapturePhase::Idle if !self.active_jobs.is_empty() => EchoState::Transcribing,
            CapturePhase::Idle => self.settled_state,
        }
    }
}

fn capture_error(error: CaptureErrorCode) -> EchoErrorCode {
    match error {
        CaptureErrorCode::VoiceIsolationUnavailable => EchoErrorCode::VoiceIsolationUnavailable,
        CaptureErrorCode::MicrophonePermissionDenied => EchoErrorCode::MicrophonePermissionDenied,
        CaptureErrorCode::MicrophoneUnavailable | CaptureErrorCode::DeviceUnavailable => {
            EchoErrorCode::MicrophoneUnavailable
        }
        CaptureErrorCode::HostedModelRequired => EchoErrorCode::HostedModelRequired,
        _ => EchoErrorCode::CaptureFailed,
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
