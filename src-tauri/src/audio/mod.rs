//! Process-wide native microphone capture authority.
//!
//! The Tauri adapter reserves an intent before awaiting permission, then calls
//! `begin`. All blocking methods must run through `spawn_blocking`; the actor
//! thread is the only owner of the CPAL stream.

mod actor;
mod artifacts;
mod backend;
mod converter;
mod device_observation;
mod gate;
pub(crate) mod inputs;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod isolation;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) use isolation::tests::vowel;
mod processing;
mod protected;
mod regular_drafts;
mod resample;
mod segmenter;
mod sounds;
mod tail_level;
mod types;
pub(crate) mod wav;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::services::dictation::replacements::Matcher;
use crate::services::dictation::{AcceptDraft, FrozenJobSettings, JobRequest};
use actor::{ActorCommand, ActorDependencies, AudioActor};
use backend::{CaptureBackend, CpalCaptureBackend};
use gate::CaptureGate;
pub(crate) use regular_drafts::{RegularDrafts, Wake};
pub(crate) use tail_level::{tail_level, TailLevel};
pub(crate) use types::{
    level_clock_ms, AudioLevel, LevelSink, LEVEL_INTERVAL, LEVEL_LIFETIME,
    MAXIMUM_CAPTURE_DURATION, MAXIMUM_SEGMENTS,
};
pub(crate) use wav::encode_wav;

#[cfg(test)]
use types::{CaptureSnapshot, PcmHeadroom};

pub use types::{
    ArtifactReleaseDisposition, ArtifactReleaseRequest, AudioArtifactLease, AudioArtifactMetadata,
    AudioCapturePolicy, AudioSegment, CancelCapture, CaptureError, CaptureErrorCode, CaptureEvent,
    CaptureEventSink, CaptureIntent, CapturePhase, CapturePurpose, CaptureReservation,
    CaptureSessionMetadata, NativeAudioArtifact, SegmentCutKind, StopCapture, TrustedCaptureOwner,
};

#[derive(Clone)]
pub struct DesktopAudioCapture {
    inner: Arc<CoordinatorInner>,
}

struct CoordinatorInner {
    gate: Arc<CaptureGate>,
    install_barrier: AtomicBool,
    commands: mpsc::Sender<ActorCommand>,
    worker: Mutex<Option<JoinHandle<()>>>,
    operation_timeout: Duration,
    diagnostics: crate::microphone_diagnostic_event::DiagnosticControl,
    #[cfg(test)]
    backend_events: Arc<Mutex<SyncSender<backend::BackendEvent>>>,
    /// How many commands that want a reply the actor was sent.
    #[cfg(test)]
    requests: std::sync::atomic::AtomicUsize,
    /// What one test does once, right before a second press or its stage asks for the gate.
    #[cfg(test)]
    before_recopy: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DesktopAudioCapture {
    pub(crate) fn recording_level_current(&self, level: &AudioLevel) -> bool {
        let gate = &self.inner.gate;
        gate.pending().is_some_and(|(_, _, intent, session)| {
            intent == level.intent_id
                && session.as_ref() == Some(&level.session_id)
                && gate.is_recording(level.generation)
        })
    }

    pub(crate) fn start(
        policy: AudioCapturePolicy,
        event_sink: CaptureEventSink,
        level_sink: LevelSink,
    ) -> Result<Self, CaptureError> {
        Self::start_metered(CpalCaptureBackend, policy, event_sink, Some(level_sink))
    }

    #[cfg(test)]
    fn start_with_backend<Backend: CaptureBackend>(
        backend: Backend,
        policy: AudioCapturePolicy,
        event_sink: CaptureEventSink,
    ) -> Result<Self, CaptureError> {
        Self::start_metered(backend, policy, event_sink, None)
    }

    fn start_metered<Backend: CaptureBackend>(
        backend: Backend,
        policy: AudioCapturePolicy,
        event_sink: CaptureEventSink,
        level_sink: Option<LevelSink>,
    ) -> Result<Self, CaptureError> {
        let gate = Arc::new(CaptureGate::default());
        let (commands, command_receiver) = mpsc::channel();
        let (backend_events, backend_event_receiver) = mpsc::sync_channel(32);
        #[cfg(test)]
        let test_backend_events = Arc::new(Mutex::new(backend_events.clone()));
        #[cfg(test)]
        let injected_events = test_backend_events.clone();
        let actor_gate = Arc::clone(&gate);
        let diagnostics = crate::microphone_diagnostic_event::DiagnosticControl::default();
        let actor_diagnostics = diagnostics.clone();
        let operation_timeout = policy.operation_timeout;
        let worker = std::thread::Builder::new()
            .name("echo-audio-capture".to_owned())
            .spawn(move || {
                AudioActor::new(
                    backend,
                    ActorDependencies {
                        gate: actor_gate,
                        policy,
                        event_sink,
                        level_sink,
                        backend_events: backend_event_receiver,
                        backend_event_sender: backend_events,
                        #[cfg(test)]
                        injected_events,
                        diagnostics: actor_diagnostics,
                    },
                )
                .run(command_receiver);
            })
            .map_err(|_| {
                CaptureError::new(CaptureErrorCode::CoordinatorUnavailable, "actor_start")
            })?;
        Ok(Self {
            inner: Arc::new(CoordinatorInner {
                gate,
                install_barrier: AtomicBool::new(false),
                commands,
                worker: Mutex::new(Some(worker)),
                operation_timeout,
                diagnostics,
                #[cfg(test)]
                backend_events: test_backend_events,
                #[cfg(test)]
                requests: Default::default(),
                #[cfg(test)]
                before_recopy: Default::default(),
            }),
        })
    }

    pub fn reserve(
        &self,
        owner: TrustedCaptureOwner,
        intent: CaptureIntent,
    ) -> Result<CaptureReservation, CaptureError> {
        let reservation = self
            .inner
            .gate
            .reserve(owner, intent, self.inner.diagnostics.token())?;
        // Read after reserving: the update gate sets the barrier before it reads
        // reservations, so at least one side sees the other.
        if self.inner.install_barrier.load(Ordering::SeqCst) {
            self.inner.gate.release(reservation.generation);
            return Err(CaptureError::new(
                CaptureErrorCode::UpdateInstalling,
                "reserve",
            ));
        }
        if self
            .inner
            .commands
            .send(ActorCommand::Reserved(reservation.clone()))
            .is_err()
        {
            self.inner.gate.release(reservation.generation);
            return Err(unavailable("reserve"));
        }
        Ok(reservation)
    }

    /// True while a capture reservation or session exists.
    #[cfg_attr(not(echo_update_install), allow(dead_code))]
    pub fn has_reservation(&self) -> bool {
        self.inner.gate.pending().is_some()
    }

    /// While set, every new reservation is refused with `UpdateInstalling`.
    /// Set it before reading `has_reservation`, mirroring the order in `reserve`.
    #[cfg_attr(not(echo_update_install), allow(dead_code))]
    pub fn set_install_barrier(&self, closed: bool) {
        self.inner.install_barrier.store(closed, Ordering::SeqCst);
    }

    pub(crate) fn hold_permission(
        &self,
        reservation: &CaptureReservation,
        activity: crate::services::local_engine::Activity,
    ) -> Result<(), CaptureError> {
        self.inner.gate.hold_permission(reservation, activity)
    }

    pub(crate) fn last_generation(&self) -> u64 {
        self.inner.gate.last_generation()
    }

    /// A question that can be asked later: whether nobody has reserved a capture since.
    pub(crate) fn newest(
        &self,
        reservation: &CaptureReservation,
    ) -> impl Fn() -> bool + Send + Sync + 'static {
        let (gate, generation) = (Arc::clone(&self.inner.gate), reservation.generation);
        move || gate.last_generation() == generation
    }

    /// Lets text of a recording that is sent in pieces be corrected while it runs, if its frozen
    /// settings allow that. `accept` gets the answers.
    pub(crate) fn prepare_drafts(
        &self,
        reservation: &CaptureReservation,
        accept: AcceptDraft,
    ) -> Option<Arc<RegularDrafts>> {
        RegularDrafts::prepare(&self.inner.gate, reservation, accept)
    }

    /// Accepts, once, that the key press of the running recording dictates. Its drafts hear of it
    /// when the answer is dropped.
    pub(crate) fn confirm_drafts(
        &self,
        intent_id: &str,
        session_id: &str,
    ) -> Result<Wake, CaptureError> {
        self.inner
            .gate
            .confirm_drafts(intent_id, session_id)
            .ok_or_else(|| CaptureError::new(CaptureErrorCode::InvalidReservation, "confirm"))
    }

    /// The drafts of the running recording for the dictation that leased its first pieces, once.
    pub(crate) fn bind_drafts(
        &self,
        request: &JobRequest,
        route: &Arc<FrozenJobSettings>,
        replacements: &Arc<Matcher>,
    ) -> Option<Arc<RegularDrafts>> {
        let drafts = self.inner.gate.unbound_drafts()?;
        drafts.bind(request, route, replacements).then_some(drafts)
    }

    pub(crate) fn is_current(&self, reservation: &CaptureReservation) -> bool {
        self.inner.gate.is_current(reservation.generation)
    }

    /// The generation of the dictation of the overlay that a fresh gesture is about, if that still
    /// runs or starts.
    pub(crate) fn gesture_target(&self, intent_id: &str, session_id: Option<&str>) -> Option<u64> {
        self.inner.gate.gesture_target(intent_id, session_id)
    }

    /// The second press of a recording came before its start. That start is refused once it comes.
    pub(crate) fn refuse_start(&self, intent_id: &str) {
        self.inner.gate.refuse_start(&CancelCapture {
            owner: TrustedCaptureOwner::from_window_label("overlay"),
            intent_id: intent_id.to_owned(),
            session_id: None,
            reason: "recopy_gesture",
        });
    }

    /// The session that this capture got, also after it is over, until a newer capture gets one.
    pub(crate) fn session_of(&self, generation: u64) -> Option<String> {
        self.inner.gate.session_of(generation)
    }

    /// Blocking. Closes the microphone of a running recording and keeps its audio unfinished. `stop`
    /// then finishes it and a cancellation discards it. Without either it is discarded in the end.
    /// It can wait behind other work, so `may_act` is asked only when its turn comes, on the thread of
    /// the capture. That must not take a lock.
    pub(crate) fn stage(
        &self,
        request: StopCapture,
        may_act: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), CaptureError> {
        self.request(|reply| ActorCommand::Stage(request, Box::new(may_act), reply))?
    }

    #[cfg(test)]
    pub(crate) fn cancel_recopy(
        &self,
        request: CancelCapture,
        mark: impl FnOnce(),
    ) -> Result<(), CaptureError> {
        self.cancel_recopy_of(None, request, || {
            mark();
            true
        })
    }

    /// Blocking. A revoked reservation alone does not prove its stream has closed. Refuses any capture
    /// but the generation `expected` when that is known. `mark` is asked last, right before the capture
    /// is taken away. With `false` nothing is.
    pub(crate) fn cancel_recopy_of(
        &self,
        expected: Option<u64>,
        request: CancelCapture,
        mark: impl FnOnce() -> bool,
    ) -> Result<(), CaptureError> {
        if request.owner.as_str() != "overlay" || request.reason != "recopy_gesture" {
            return Err(CaptureError::new(
                CaptureErrorCode::InvalidOwner,
                "recopy_cancel",
            ));
        }
        #[cfg(test)]
        {
            let act = self.inner.before_recopy.lock().unwrap().take();
            if let Some(act) = act {
                act();
            }
        }
        let (reply, response) = mpsc::sync_channel(1);
        let generation =
            self.inner
                .gate
                .cancel_recopy(&request, expected, mark, |generation, session_id| {
                    self.inner
                        .commands
                        .send(ActorCommand::CancelRecopy {
                            generation,
                            intent_id: request.intent_id.clone(),
                            session_id,
                            reply,
                        })
                        .map_err(|_| unavailable("recopy_cancel"))
                })?;
        let confirmed = self.await_reply(response);
        let current = self.inner.gate.finish_recopy(generation)?;
        if confirmed? && current {
            Ok(())
        } else {
            Err(CaptureError::new(
                CaptureErrorCode::InvalidReservation,
                "recopy_cancel",
            ))
        }
    }

    pub fn begin(
        &self,
        reservation: CaptureReservation,
    ) -> Result<CaptureSessionMetadata, CaptureError> {
        let generation = reservation.generation;
        match self.request(|reply| ActorCommand::Begin(reservation, reply)) {
            Err(error) if error.stage == "actor_timeout" => {
                self.inner.gate.invalidate(generation);
                Err(error)
            }
            result => result?,
        }
    }

    pub fn stop(&self, request: StopCapture) -> Result<AudioArtifactMetadata, CaptureError> {
        self.request(|reply| ActorCommand::Stop(request, reply))?
    }

    pub fn cancel(&self, request: CancelCapture) -> Result<(), CaptureError> {
        if self.inner.gate.cancel(&request)? {
            self.enqueue_cancel(request)?;
        }
        Ok(())
    }

    pub(crate) fn cancel_start(&self, reservation: &CaptureReservation, reason: &'static str) {
        let request = CancelCapture {
            owner: reservation.owner.clone(),
            intent_id: reservation.intent_id.clone(),
            session_id: None,
            reason,
        };
        if self
            .inner
            .gate
            .cancel_generation(&request, Some(reservation.generation))
            .unwrap_or(false)
        {
            let _ = self.enqueue_cancel(request);
        }
    }

    fn enqueue_cancel(&self, request: CancelCapture) -> Result<(), CaptureError> {
        self.inner
            .commands
            .send(ActorCommand::Cancel(request))
            .map_err(|_| unavailable("cancel"))
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Result<CaptureSnapshot, CaptureError> {
        self.request(ActorCommand::Snapshot)
    }

    pub fn lease_artifact(
        &self,
        owner: TrustedCaptureOwner,
        artifact_id: String,
    ) -> Result<AudioArtifactLease, CaptureError> {
        self.request(|reply| ActorCommand::Lease(owner, artifact_id, reply))?
    }

    pub fn read_artifact(
        &self,
        owner: TrustedCaptureOwner,
        artifact_id: String,
        lease_id: String,
    ) -> Result<NativeAudioArtifact, CaptureError> {
        self.request(|reply| ActorCommand::Read(owner, artifact_id, lease_id, reply))?
    }

    pub fn release_artifact(&self, request: ArtifactReleaseRequest) -> Result<(), CaptureError> {
        self.request(|reply| ActorCommand::Release(request, reply))?
    }

    // Called from the actor's event sink. Never wait for a reply here.
    pub(crate) fn reject_sealed(
        &self,
        owner: TrustedCaptureOwner,
        artifact_id: String,
        at_capacity: bool,
    ) {
        let _ = self.inner.commands.send(ActorCommand::RejectSealed {
            owner,
            artifact_id,
            at_capacity,
        });
    }

    pub(crate) fn was_rejected(&self, request: StopCapture, artifact_id: String) -> bool {
        self.request(|reply| ActorCommand::WasRejected(request, artifact_id, reply))
            .unwrap_or(false)
    }

    pub fn cleanup_owner(&self, owner: TrustedCaptureOwner) -> Result<(), CaptureError> {
        self.inner.gate.cancel_owner(&owner);
        self.inner
            .commands
            .send(ActorCommand::CleanupOwner(owner))
            .map_err(|_| unavailable("owner_cleanup"))
    }

    pub fn apply_diagnostics_setting(
        &self,
        revision: u64,
        enabled: bool,
    ) -> Result<(), CaptureError> {
        if !self.inner.diagnostics.apply(revision, enabled) {
            return Ok(());
        }
        self.inner
            .commands
            .send(ActorCommand::DiagnosticsChanged)
            .map_err(|_| unavailable("diagnostics_setting"))
    }

    pub fn shutdown(&self) {
        self.inner.shutdown();
    }

    fn request<T>(
        &self,
        command: impl FnOnce(SyncSender<T>) -> ActorCommand,
    ) -> Result<T, CaptureError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.inner
            .commands
            .send(command(reply))
            .map_err(|_| unavailable("actor_request"))?;
        #[cfg(test)]
        self.inner.requests.fetch_add(1, Ordering::Release);
        self.await_reply(response)
    }

    fn await_reply<T>(&self, response: mpsc::Receiver<T>) -> Result<T, CaptureError> {
        response
            .recv_timeout(self.inner.operation_timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => unavailable("actor_timeout"),
                mpsc::RecvTimeoutError::Disconnected => unavailable("actor_response"),
            })
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn lose_processor(&self) {
        self.request(ActorCommand::LoseProcessor).unwrap();
    }

    /// Grows once another command waits for the actor, also while that is busy.
    #[cfg(test)]
    pub(crate) fn requests(&self) -> usize {
        self.inner.requests.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn before_recopy(&self, act: impl FnOnce() + Send + 'static) {
        *self.inner.before_recopy.lock().unwrap() = Some(Box::new(act));
    }

    #[cfg(test)]
    pub(crate) fn freeze_time(&self) {
        self.request(ActorCommand::FreezeTime).unwrap();
    }

    #[cfg(test)]
    pub(crate) fn advance_time(&self, duration: Duration) {
        self.request(|reply| ActorCommand::AdvanceTime(duration, reply))
            .unwrap();
    }

    #[cfg(test)]
    fn stop_after(
        &self,
        duration: Duration,
        request: StopCapture,
    ) -> Result<AudioArtifactMetadata, CaptureError> {
        self.request(|reply| ActorCommand::StopAfter(duration, request, reply))?
    }

    #[cfg(test)]
    fn inject_backend_event(&self, event: backend::BackendEvent) {
        self.inner
            .backend_events
            .lock()
            .unwrap()
            .try_send(event)
            .unwrap();
    }

    #[cfg(test)]
    fn inject_diagnostics_refresh(&self) {
        self.inner
            .commands
            .send(ActorCommand::DiagnosticsChanged)
            .unwrap();
    }

    #[cfg(test)]
    fn diagnostics_active(&self) -> bool {
        self.request(ActorCommand::DiagnosticsActive).unwrap()
    }
}

impl CoordinatorInner {
    fn shutdown(&self) {
        let worker = self.worker.lock().ok().and_then(|mut value| value.take());
        if let Some(worker) = worker {
            self.gate.invalidate_current();
            let _ = self.commands.send(ActorCommand::Shutdown);
            let deadline = Instant::now() + Duration::from_millis(250);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

impl Drop for CoordinatorInner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn unavailable(stage: &'static str) -> CaptureError {
    CaptureError::new(CaptureErrorCode::CoordinatorUnavailable, stage)
}

#[cfg(test)]
pub(crate) mod tests;
