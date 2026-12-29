use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::regular_drafts::{RegularDrafts, Wake};
use super::types::{
    CancelCapture, CaptureError, CaptureErrorCode, CaptureIntent, CapturePurpose,
    CaptureReservation, TrustedCaptureOwner,
};

#[derive(Clone)]
struct ActiveIntent {
    owner: TrustedCaptureOwner,
    intent_id: String,
    purpose: CapturePurpose,
    phase: super::types::CapturePhase,
    generation: u64,
    session_id: Option<String>,
    /// Its microphone is closed, and it waits for a commit or a cancellation.
    is_staged: bool,
    permission: Option<crate::services::local_engine::Activity>,
    /// Open only while this recording runs.
    drafts: Weak<RegularDrafts>,
    /// Told that this recording has ended, also when its drafts were let go of before that.
    is_over: Option<Arc<AtomicBool>>,
}

impl ActiveIntent {
    /// Ends the drafts of this recording with it, and lets go of them. Whoever locked the gate declares
    /// the place for the answer before that, so it wakes the others once the gate is unlocked.
    fn end_drafts(&mut self) -> Option<Wake> {
        if let Some(is_over) = self.is_over.take() {
            is_over.store(true, Ordering::Release);
        }
        std::mem::take(&mut self.drafts)
            .upgrade()
            .map(RegularDrafts::end)
    }
}

#[derive(Default)]
pub(crate) struct CaptureGate {
    state: Mutex<GateState>,
    pub(super) sounds: super::sounds::Sounds,
    next_generation: AtomicU64,
    current_generation: AtomicU64,
    /// The newest recording that got a session, also after it is over. Nothing else is locked while
    /// this is.
    session: Mutex<Option<(u64, String)>>,
    /// The recording whose drafts no dictation has yet, or 0. It is read without the lock, because
    /// every piece asks and most recordings have none.
    unbound_drafts: AtomicU64,
}

#[derive(Default)]
struct GateState {
    active: Option<ActiveIntent>,
    completion: Option<ActiveIntent>,
    /// The recording that a second press took away while that press still waits for the proof.
    recopy_generation: Option<u64>,
    /// Every recording that a second press took away and that the actor has not closed yet.
    recopied: Vec<u64>,
    cancelled: Vec<CancelledIntent>,
}

struct CancelledIntent {
    owner: TrustedCaptureOwner,
    intent_id: String,
    expires_at: Instant,
}

const CANCEL_TOMBSTONE_TTL: Duration = Duration::from_secs(5);
const MAX_CANCEL_TOMBSTONES: usize = 32;

impl CaptureGate {
    pub(crate) fn reserve(
        &self,
        owner: TrustedCaptureOwner,
        intent: CaptureIntent,
        diagnostics_token: Option<crate::microphone_diagnostic_event::DiagnosticToken>,
    ) -> Result<CaptureReservation, CaptureError> {
        let mut state = self.lock_state()?;
        state
            .cancelled
            .retain(|value| value.expires_at > Instant::now());
        if state
            .cancelled
            .iter()
            .any(|value| value.owner == owner && value.intent_id == intent.intent_id)
        {
            return Err(CaptureError::new(
                CaptureErrorCode::CaptureCancelled,
                "reserve",
            ));
        }
        if let Some(intent) = state.active.as_ref() {
            return Err(CaptureError::busy(intent.phase, intent.purpose));
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Release) + 1;
        state.completion = None;
        state.recopy_generation = None;
        self.sounds.reserve(generation);
        state.active = Some(ActiveIntent {
            owner: owner.clone(),
            intent_id: intent.intent_id.clone(),
            purpose: intent.purpose,
            phase: super::types::CapturePhase::PermissionPending,
            generation,
            session_id: None,
            is_staged: false,
            permission: None,
            drafts: Weak::new(),
            is_over: None,
        });
        self.current_generation.store(generation, Ordering::Release);
        Ok(CaptureReservation {
            microphone_input: None,
            sound_volume: 0,
            route: None,
            replacements: Default::default(),
            owner,
            intent_id: intent.intent_id,
            purpose: intent.purpose,
            diagnostics_token,
            live: None,
            drafts: None,
            generation,
        })
    }

    /// Ties `drafts` to the reservation that they were prepared for.
    pub(super) fn hold_drafts(
        &self,
        reservation: &CaptureReservation,
        drafts: &Arc<RegularDrafts>,
    ) -> Result<(), CaptureError> {
        let mut state = self.lock_state()?;
        let intent = state
            .active
            .as_mut()
            .filter(|intent| matches_reservation(intent, reservation))
            .filter(|_| self.is_current(reservation.generation))
            .ok_or_else(invalid_reservation)?;
        intent.drafts = Arc::downgrade(drafts);
        intent.is_over = Some(drafts.is_over.clone());
        self.unbound_drafts
            .store(reservation.generation, Ordering::Release);
        Ok(())
    }

    /// The drafts of the recording that runs now, until a dictation has them.
    pub(super) fn unbound_drafts(&self) -> Option<Arc<RegularDrafts>> {
        let generation = self.unbound_drafts.load(Ordering::Acquire);
        if generation == 0 || !self.is_current(generation) {
            return None;
        }
        self.state.lock().ok()?.active.as_ref()?.drafts.upgrade()
    }

    /// Whether the drafts of this recording had no dictation until now.
    pub(super) fn claim_drafts(&self, generation: u64) -> bool {
        self.unbound_drafts
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Accepts the gesture of this recording while it runs. A cancellation is either before that or
    /// after it.
    pub(super) fn confirm_drafts(&self, intent_id: &str, session_id: &str) -> Option<Wake> {
        let state = self.state.lock().ok()?;
        let intent = state.active.as_ref().filter(|intent| {
            intent.intent_id == intent_id
                && intent.session_id.as_deref() == Some(session_id)
                && intent.phase == super::types::CapturePhase::Recording
                && self.is_current(intent.generation)
        })?;
        intent.drafts.upgrade()?.confirm()
    }

    pub(super) fn hold_permission(
        &self,
        reservation: &CaptureReservation,
        activity: crate::services::local_engine::Activity,
    ) -> Result<(), CaptureError> {
        let mut state = self.lock_state()?;
        let intent = state
            .active
            .as_mut()
            .filter(|intent| matches_reservation(intent, reservation))
            .ok_or_else(invalid_reservation)?;
        intent.permission = Some(activity);
        Ok(())
    }

    /// Queue the barrier before another reservation can enqueue Begin. The actor may
    /// already be unwinding Begin when it receives the barrier. `expected` names the one capture
    /// that may be canceled, if the caller knows it. `mark` runs under the lock right before the
    /// capture is taken away, and leaves it alone by answering `false`.
    pub(super) fn cancel_recopy(
        &self,
        request: &CancelCapture,
        expected: Option<u64>,
        mark: impl FnOnce() -> bool,
        enqueue: impl FnOnce(u64, Option<String>) -> Result<(), CaptureError>,
    ) -> Result<u64, CaptureError> {
        let _wake;
        let mut state = self.lock_state()?;
        let invalid = || CaptureError::new(CaptureErrorCode::InvalidReservation, "recopy_cancel");
        let Some(intent) = state.active.as_ref().filter(|intent| {
            intent.owner == request.owner && intent.intent_id == request.intent_id
        }) else {
            // A capture that had its generation is over, and its intent may be used again.
            if expected.is_none() {
                add_tombstone(&mut state, request);
            }
            return Err(invalid());
        };
        let generation = intent.generation;
        if !self.is_current(generation)
            || expected.is_some_and(|id| id != generation)
            || intent.phase == super::types::CapturePhase::Stopping
            || request.session_id.is_some() && request.session_id != intent.session_id
        {
            return Err(invalid());
        }
        if !mark() {
            return Err(invalid());
        }
        let mut intent = state.active.take().unwrap();
        _wake = intent.end_drafts();
        add_tombstone(&mut state, request);
        self.sounds.revoke();
        self.current_generation.store(0, Ordering::Release);
        if let Some(activity) = intent.permission {
            activity.retire();
        }
        enqueue(generation, intent.session_id)?;
        state.recopy_generation = Some(generation);
        state.recopied.push(generation);
        Ok(generation)
    }

    /// Refuses the start of `intent_id` that has not come yet. A capture that runs stays.
    pub(super) fn refuse_start(&self, request: &CancelCapture) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let has_come = state.active.as_ref().is_some_and(|intent| {
            intent.owner == request.owner && intent.intent_id == request.intent_id
        });
        if !has_come {
            add_tombstone(&mut state, request);
        }
    }

    /// The generation of the dictation of the overlay that `intent_id` names, as long as it can still
    /// be discarded.
    pub(super) fn gesture_target(&self, intent_id: &str, session_id: Option<&str>) -> Option<u64> {
        let state = self.state.lock().ok()?;
        let intent = state.active.as_ref().filter(|intent| {
            intent.owner.as_str() == "overlay"
                && intent.purpose == CapturePurpose::PushToTalk
                && intent.intent_id == intent_id
                && intent.phase != super::types::CapturePhase::Stopping
                && session_id.is_none_or(|id| intent.session_id.as_deref() == Some(id))
                && self.is_current(intent.generation)
        })?;
        Some(intent.generation)
    }

    /// The session of this capture, also after it is over. `None` before it has one and once a newer
    /// capture has one.
    pub(super) fn session_of(&self, generation: u64) -> Option<String> {
        let session = self.session.lock().ok()?;
        let (_, id) = session.as_ref().filter(|(of, _)| *of == generation)?;
        Some(id.clone())
    }

    /// Marks the running recording as staged if it still `may_act`. A cancellation is either before
    /// that or after it. `may_act` runs under the lock, so it must not take one.
    pub(super) fn stage(&self, generation: u64, may_act: impl FnOnce() -> bool) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let running = state.active.as_mut().filter(|intent| {
            intent.generation == generation
                && intent.phase == super::types::CapturePhase::Recording
                && self.is_current(generation)
        });
        running
            .filter(|_| may_act())
            .map(|intent| intent.is_staged = true)
            .is_some()
    }

    /// Whether the microphone of this recording is open.
    pub(super) fn is_recording(&self, generation: u64) -> bool {
        self.is_current(generation)
            && self.state.lock().is_ok_and(|state| {
                state.active.as_ref().is_some_and(|intent| {
                    intent.phase == super::types::CapturePhase::Recording && !intent.is_staged
                })
            })
    }

    /// Whether a second press took this recording away, even if that no longer waits for its end.
    pub(super) fn is_recopy(&self, generation: u64) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.recopied.contains(&generation))
    }

    /// The actor has closed this recording for its second press.
    pub(super) fn close_recopy(&self, generation: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.recopied.retain(|id| *id != generation);
        }
    }

    pub(super) fn finish_recopy(&self, generation: u64) -> Result<bool, CaptureError> {
        Ok(self
            .lock_state()?
            .recopy_generation
            .take_if(|value| *value == generation)
            .is_some())
    }

    pub(crate) fn attach_session(
        &self,
        reservation: &CaptureReservation,
        session_id: &str,
    ) -> Result<(), CaptureError> {
        let mut state = self.lock_state()?;
        let intent = state.active.as_mut().ok_or_else(invalid_reservation)?;
        if !matches_reservation(intent, reservation) {
            return Err(invalid_reservation());
        }
        intent.permission = None;
        intent.session_id = Some(session_id.to_owned());
        if let Ok(mut session) = self.session.lock() {
            *session = Some((reservation.generation, session_id.to_owned()));
        }
        Ok(())
    }

    pub(crate) fn set_phase(&self, generation: u64, phase: super::types::CapturePhase) {
        let _wake;
        if let Ok(mut state) = self.state.lock() {
            if let Some(intent) = state
                .active
                .as_mut()
                .filter(|intent| intent.generation == generation)
            {
                if phase == super::types::CapturePhase::Stopping {
                    self.sounds.revoke_start(generation);
                    _wake = intent.end_drafts();
                }
                intent.phase = phase;
            }
        }
    }

    pub(crate) fn cancel(&self, request: &CancelCapture) -> Result<bool, CaptureError> {
        self.cancel_generation(request, None)
    }

    pub(super) fn cancel_generation(
        &self,
        request: &CancelCapture,
        generation: Option<u64>,
    ) -> Result<bool, CaptureError> {
        let _wake;
        let mut state = self.lock_state()?;
        if generation.is_some_and(|id| !self.is_current(id)) {
            return Ok(false);
        }
        let Some(intent) = state.active.as_mut() else {
            if state.completion.as_ref().is_some_and(|intent| {
                intent.owner == request.owner
                    && intent.intent_id == request.intent_id
                    && request
                        .session_id
                        .as_ref()
                        .is_none_or(|id| intent.session_id.as_ref() == Some(id))
            }) {
                self.sounds.revoke();
                state.completion = None;
            }
            add_tombstone(&mut state, request);
            return Ok(false);
        };
        if intent.owner != request.owner || intent.intent_id != request.intent_id {
            add_tombstone(&mut state, request);
            return Ok(false);
        }
        if request
            .session_id
            .as_deref()
            .is_some_and(|session_id| intent.session_id.as_deref() != Some(session_id))
        {
            return Err(CaptureError::new(
                CaptureErrorCode::InvalidReservation,
                "cancel",
            ));
        }
        _wake = intent.end_drafts();
        add_tombstone(&mut state, request);
        state.active = None;
        self.sounds.revoke();
        self.current_generation.store(0, Ordering::Release);
        Ok(true)
    }

    pub(crate) fn release(&self, generation: u64) {
        self.release_current(generation, false);
    }

    pub(crate) fn release_current(&self, generation: u64, completion: bool) -> bool {
        let _wake;
        if let Ok(mut state) = self.state.lock() {
            if state
                .active
                .as_ref()
                .is_some_and(|intent| intent.generation == generation)
            {
                let current = self.current_generation.swap(0, Ordering::AcqRel) == generation;
                let mut active = state.active.take();
                _wake = active.as_mut().and_then(ActiveIntent::end_drafts);
                if current && completion {
                    self.sounds.allow_stop(generation);
                    state.completion = active;
                } else {
                    self.sounds.revoke();
                }
                return current;
            }
        }
        false
    }

    pub(crate) fn invalidate(&self, generation: u64) {
        let _wake;
        if let Ok(mut state) = self.state.lock() {
            _wake = state
                .active
                .as_mut()
                .filter(|intent| intent.generation == generation)
                .and_then(ActiveIntent::end_drafts);
            state
                .recopy_generation
                .take_if(|value| *value == generation);
            if self
                .current_generation
                .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
                || state
                    .completion
                    .as_ref()
                    .is_some_and(|intent| intent.generation == generation)
            {
                self.sounds.revoke();
            }
        }
    }

    pub(crate) fn invalidate_current(&self) {
        let _wake;
        let mut state = self.state.lock();
        if let Ok(state) = state.as_mut() {
            _wake = state.active.as_mut().and_then(ActiveIntent::end_drafts);
            state.recopy_generation = None;
        }
        self.sounds.revoke();
        self.current_generation.store(0, Ordering::Release);
    }

    pub(crate) fn cancel_owner(&self, owner: &TrustedCaptureOwner) {
        let _wake;
        if let Ok(mut state) = self.state.lock() {
            if owner.as_str() == "overlay" {
                state.recopy_generation = None;
            }
            if let Some(mut intent) = state.active.take_if(|intent| intent.owner == *owner) {
                _wake = intent.end_drafts();
                self.sounds.revoke();
                self.current_generation.store(0, Ordering::Release);
            }
            if state
                .completion
                .as_ref()
                .is_some_and(|intent| intent.owner == *owner)
            {
                self.sounds.revoke();
                state.completion = None;
            }
            state.cancelled.retain(|intent| intent.owner != *owner);
        }
    }

    pub(super) fn last_generation(&self) -> u64 {
        self.next_generation.load(Ordering::Acquire)
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.current_generation.load(Ordering::Acquire) == generation
    }

    pub(crate) fn pending(
        &self,
    ) -> Option<(
        super::types::CapturePhase,
        CapturePurpose,
        String,
        Option<String>,
    )> {
        self.state.lock().ok().and_then(|state| {
            state.active.as_ref().map(|intent| {
                (
                    intent.phase,
                    intent.purpose,
                    intent.intent_id.clone(),
                    intent.session_id.clone(),
                )
            })
        })
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, GateState>, CaptureError> {
        self.state.lock().map_err(|_| {
            CaptureError::new(CaptureErrorCode::CoordinatorUnavailable, "capture_gate")
        })
    }
}

fn add_tombstone(state: &mut GateState, request: &CancelCapture) {
    state
        .cancelled
        .retain(|value| value.expires_at > Instant::now());
    if state.cancelled.len() >= MAX_CANCEL_TOMBSTONES {
        state.cancelled.remove(0);
    }
    state.cancelled.push(CancelledIntent {
        owner: request.owner.clone(),
        intent_id: request.intent_id.clone(),
        expires_at: Instant::now() + CANCEL_TOMBSTONE_TTL,
    });
}

fn matches_reservation(intent: &ActiveIntent, reservation: &CaptureReservation) -> bool {
    intent.owner == reservation.owner
        && intent.intent_id == reservation.intent_id
        && intent.purpose == reservation.purpose
        && intent.generation == reservation.generation
}

fn invalid_reservation() -> CaptureError {
    CaptureError::new(CaptureErrorCode::InvalidReservation, "begin")
}
