//! Whether the text of one recording that is sent in finished pieces may be corrected while the user
//! still speaks, and since when. The capture gate opens and closes it. It holds no audio and no text.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::Instant;

use super::gate::CaptureGate;
use super::types::{CapturePurpose, CaptureReservation, TrustedCaptureOwner};
use crate::services::dictation::replacements::Matcher;
use crate::services::dictation::{AcceptDraft, FrozenJobSettings, JobRequest};
use crate::services::transcription_jobs::Newest;

#[derive(Clone, Copy)]
enum Stage {
    Starting,
    /// The microphone delivers audio, and the key press may still become a repeat gesture.
    Recording,
    /// Since when the key press is known to dictate.
    Confirmed(Instant),
    Ended,
}

struct Artifact {
    session_id: String,
    artifact_id: String,
}

pub(crate) struct RegularDrafts {
    owner: TrustedCaptureOwner,
    intent_id: String,
    generation: u64,
    gate: Weak<CaptureGate>,
    route: Weak<FrozenJobSettings>,
    replacements: Weak<Matcher>,
    artifact: OnceLock<Artifact>,
    stage: watch::Sender<Stage>,
    /// Whether the recording itself has ended. Only the gate says so: the end of the permission ends
    /// the stage above alone.
    pub(super) is_over: Arc<AtomicBool>,
    accept: AcceptDraft,
    runtime: Handle,
}

impl fmt::Debug for RegularDrafts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RegularDrafts")
    }
}

/// Wakes whoever waits for these drafts when it is dropped. The gate marks a change while it is
/// locked and drops this after that.
#[must_use]
pub(crate) struct Wake(Arc<RegularDrafts>);

impl Drop for Wake {
    fn drop(&mut self) {
        self.0.stage.send_modify(|_| {});
    }
}

impl RegularDrafts {
    /// `None` unless the overlay records this in pieces and its frozen settings let a hosted model
    /// have drafts. `accept` takes the answers for this recording alone.
    pub(super) fn prepare(
        gate: &Arc<CaptureGate>,
        reservation: &CaptureReservation,
        accept: AcceptDraft,
    ) -> Option<Arc<Self>> {
        let route = reservation.route.as_ref()?;
        let is_regular = reservation.owner.as_str() == "overlay"
            && reservation.purpose == CapturePurpose::PushToTalk
            && reservation.live.is_none()
            && !route.live;
        if !is_regular || !is_permitted(route) {
            return None;
        }
        let drafts = Arc::new(Self {
            owner: reservation.owner.clone(),
            intent_id: reservation.intent_id.clone(),
            generation: reservation.generation,
            gate: Arc::downgrade(gate),
            route: Arc::downgrade(route),
            replacements: Arc::downgrade(&reservation.replacements),
            artifact: OnceLock::new(),
            stage: watch::Sender::new(Stage::Starting),
            is_over: Arc::default(),
            accept,
            runtime: Handle::current(),
        });
        gate.hold_drafts(reservation, &drafts).ok()?;
        Some(drafts)
    }

    /// Names the one artifact that this recording fills.
    pub(super) fn name(&self, session_id: &str, artifact_id: &str) {
        self.artifact.get_or_init(|| Artifact {
            session_id: session_id.to_owned(),
            artifact_id: artifact_id.to_owned(),
        });
    }

    /// The recording began. Answers whether the overlay must say when its key press dictates. If the
    /// permission has ended by now it is not asked, so the drafts end here.
    pub(super) fn begin(self: &Arc<Self>) -> bool {
        if !self.is_permitted() {
            drop(self.clone().end());
            return false;
        }
        self.mark(|stage| matches!(stage, Stage::Starting).then_some(Stage::Recording))
    }

    /// Accepts the gesture of the running recording, once. Without the permission the gesture counts
    /// all the same and ends the drafts: a refusal would make the overlay cancel the recording.
    pub(super) fn confirm(self: &Arc<Self>) -> Option<Wake> {
        let next = if self.is_permitted() {
            Stage::Confirmed(Instant::now())
        } else {
            Stage::Ended
        };
        self.mark(|stage| matches!(stage, Stage::Recording).then_some(next))
            .then(|| Wake(self.clone()))
    }

    /// Ends the drafts at once, however often it is called.
    pub(super) fn end(self: Arc<Self>) -> Wake {
        self.mark(|_| Some(Stage::Ended));
        Wake(self)
    }

    /// Whether `request` with its frozen `route` and `replacements` is this very recording. Only the
    /// first that is gets the drafts.
    pub(super) fn bind(
        &self,
        request: &JobRequest,
        route: &Arc<FrozenJobSettings>,
        replacements: &Arc<Matcher>,
    ) -> bool {
        let is_own = self.artifact.get().is_some_and(|own| {
            own.session_id == request.session_id && own.artifact_id == request.artifact_id
        });
        is_own
            && self.owner.as_str() == request.owner
            && self.intent_id == request.intent_id
            && self.intent_id == request.artifact_intent_id
            && std::ptr::eq(self.route.as_ptr(), Arc::as_ptr(route))
            && std::ptr::eq(self.replacements.as_ptr(), Arc::as_ptr(replacements))
            && self.is_open()
            && (self.gate.upgrade()).is_some_and(|gate| gate.claim_drafts(self.generation))
    }

    pub(crate) fn is_open(&self) -> bool {
        !matches!(*self.stage.borrow(), Stage::Ended)
    }

    /// Whether the user still records, with or without drafts. The answer outlives these drafts and
    /// keeps nothing of them.
    pub(crate) fn hears(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let is_over = self.is_over.clone();
        move || !is_over.load(Ordering::Acquire)
    }

    /// Resolves once `is_open` answers false.
    pub(crate) async fn ended(&self) {
        let mut stage = self.stage.subscribe();
        let _ = stage.wait_for(|now| matches!(now, Stage::Ended)).await;
    }

    /// The moment of the gesture, or `None` once there can be none any more.
    pub(crate) async fn confirmed(&self) -> Option<Instant> {
        let mut stage = self.stage.subscribe();
        let is_decided = |now: &Stage| matches!(now, Stage::Confirmed(_) | Stage::Ended);
        let decided = *stage.wait_for(is_decided).await.ok()?;
        match decided {
            Stage::Confirmed(at) => Some(at),
            _ => None,
        }
    }

    /// Whether nobody has reserved a capture since this one.
    pub(crate) fn newest(&self) -> Newest {
        let (gate, generation) = (self.gate.clone(), self.generation);
        Arc::new(move || {
            gate.upgrade()
                .is_some_and(|gate| gate.last_generation() == generation)
        })
    }

    pub(crate) fn accept(&self) -> AcceptDraft {
        self.accept.clone()
    }

    /// Where the recording was started. Its drafts run there, on the clock of its gesture.
    pub(crate) fn runtime(&self) -> &Handle {
        &self.runtime
    }

    fn is_permitted(&self) -> bool {
        self.route
            .upgrade()
            .is_some_and(|route| is_permitted(&route))
    }

    /// Changes the stage without waking anybody. Answers whether it did.
    fn mark(&self, next: impl FnOnce(Stage) -> Option<Stage>) -> bool {
        let mut is_changed = false;
        self.stage.send_if_modified(|stage| {
            if let Some(next) = next(*stage) {
                *stage = next;
                is_changed = true;
            }
            false
        });
        if !self.is_open() {
            // No dictation gets them any more, so no piece has to ask the gate for them.
            if let Some(gate) = self.gate.upgrade() {
                gate.claim_drafts(self.generation);
            }
        }
        is_changed
    }
}

fn is_permitted(route: &FrozenJobSettings) -> bool {
    route
        .correction
        .as_ref()
        .is_some_and(|correction| correction.ready.gets_drafts() && !correction.ready.revoked())
}
