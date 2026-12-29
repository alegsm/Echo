use super::setup::drop_stream;
use super::telemetry::*;
use super::*;

/// Events handled per drain; matches the backend event queue's capacity (`mpsc::sync_channel(32)`
/// in `DesktopAudioCapture::start_with_backend`), so one drain empties a queue nobody refills.
const BACKEND_EVENT_BATCH: usize = 32;

impl<Backend: CaptureBackend> AudioActor<Backend> {
    pub(super) fn drain_capture(&mut self) {
        let Some(mut active) = self.active.take_if(|active| active.staged.is_none()) else {
            return;
        };
        let before = active.stored_segment_count;
        let result = self.drain_active(&mut active);
        if result.is_ok() && self.gate.is_current(active.reservation.generation) {
            if let (Some(meter), Some(sink)) = (&mut active.meter, &self.level_sink) {
                if let Some(level) =
                    meter.publish(self.now(), &active.reservation, &active.session_id)
                {
                    if !sink(level) {
                        active.meter = None;
                    }
                }
            }
        }
        let artifact_id = active.artifact_id.clone();
        // The pieces of a live recording wait for its end.
        let closed = active.live().is_none()
            && active.stored_segment_count > before
            && self.gate.is_current(active.reservation.generation);
        self.active = Some(active);
        match result {
            Err(error) => self.cancel_active(error.code, "segment_failed"),
            Ok(()) if closed => {
                #[cfg(target_os = "macos")]
                if before == 0 {
                    crate::services::performance::mark_piece();
                }
                self.emit_active("segment_closed", None, Some(&artifact_id));
            }
            Ok(()) => {}
        }
    }

    pub(super) fn update_diagnostics(&mut self) {
        let token = self.diagnostics.token();
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if token.is_some()
            && active
                .diagnostics
                .as_ref()
                .is_some_and(crate::microphone_diagnostics::MicrophoneDiagnostics::is_active)
        {
            return;
        }
        self.retire_invalid_diagnostics();
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if let Some(token) = token {
            let (capture_path, purpose) = active.reservation.purpose.diagnostic_labels();
            crate::microphone_diagnostics::CaptureDiagnosticIdentity::new(
                capture_path,
                purpose,
                &active.reservation.intent_id,
            )
            .with_token(Some(token))
            .emit(
                &active.session_id,
                "native_observation_unavailable",
                log::Level::Warn,
                crate::microphone_diagnostics::MicrophoneFields {
                    reason: Some("enabled_mid_capture_next_session"),
                    ..Default::default()
                },
            );
        }
    }

    pub(super) fn retire_invalid_diagnostics(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active
            .diagnostics
            .as_ref()
            .is_none_or(crate::microphone_diagnostics::MicrophoneDiagnostics::is_active)
        {
            return;
        }
        if let Some(observer) = active.diagnostics.take() {
            observer.shutdown();
        }
        active.device_observer.take();
    }

    /// Applies one backend event to the current capture, in either capture phase.
    /// Returns readiness or the terminal code that `wait_for_first_callback` reports.
    pub(super) fn handle_backend_event(
        &mut self,
        event: BackendEvent,
    ) -> Option<Result<CaptureSessionMetadata, CaptureErrorCode>> {
        let (BackendEvent::FirstCallback(generation)
        | BackendEvent::PcmLimitReached(generation)
        | BackendEvent::StreamError(generation, _)
        | BackendEvent::DefaultInputChanged(generation, _)) = event;
        if self.active_generation() != Some(generation) {
            return None;
        }
        match event {
            BackendEvent::FirstCallback(_) => self
                .active
                .as_ref()
                .is_some_and(|active| active.phase == CapturePhase::WaitingForFirstCallback)
                .then(|| Ok(self.mark_callback_observed())),
            BackendEvent::PcmLimitReached(_) => {
                self.emit_active("pcm_limit", Some(CaptureErrorCode::PcmMemoryLimit), None);
                None
            }
            BackendEvent::StreamError(_, CaptureErrorCode::BufferUnderrun) => {
                self.emit_active("stream_error", Some(CaptureErrorCode::BufferUnderrun), None);
                None
            }
            BackendEvent::StreamError(_, code) => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.phase == CapturePhase::Recording)
                {
                    self.interrupt();
                    return None;
                }
                self.cancel_active(code, "stream_error");
                Some(Err(code))
            }
            BackendEvent::DefaultInputChanged(_, outcome) => {
                self.emit_active(outcome, None, None);
                if let Some(observer) = self
                    .active
                    .as_ref()
                    .and_then(|active| active.diagnostics.as_ref())
                {
                    emit_device_snapshot(observer, outcome);
                }
                None
            }
        }
    }

    /// Handles at most one batch of queued events, then the active capture's latched terminal
    /// error or readiness in case a full queue dropped it. Stops at the first readiness or
    /// terminal result, leaving later events queued for the next drain.
    ///
    /// The batch bound lets callers check cancellation, deadlines and commands between
    /// batches: callbacks can refill the queue as fast as the actor drains it (CoreAudio
    /// reports `Xrun` on every overload notification), so draining until empty could
    /// postpone the first-callback deadline indefinitely.
    pub(super) fn drain_backend_events(
        &mut self,
    ) -> Option<Result<CaptureSessionMetadata, CaptureErrorCode>> {
        for _ in 0..BACKEND_EVENT_BATCH {
            let Ok(event) = self.backend_events.try_recv() else {
                break;
            };
            if let Some(result) = self.handle_backend_event(event) {
                return Some(result);
            }
        }
        let latched = self.active.as_ref()?.buffer.latched_event()?;
        self.handle_backend_event(latched)
    }

    pub(super) fn process_backend_events(&mut self) {
        // Outside the first-callback wait nobody takes the result; handling has applied it.
        let _ = self.drain_backend_events();
    }

    fn interrupt(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        active.interrupted = true;
        let request = StopCapture {
            owner: active.reservation.owner.clone(),
            intent_id: active.reservation.intent_id.clone(),
            session_id: active.session_id.clone(),
        };
        let _ = self.stop(request);
    }

    pub(super) fn enforce_deadlines(&mut self) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if let Some(staged) = &active.staged {
            // Its audio is finished only when the overlay asks for that, never by a limit.
            if self.now() >= staged.expires_at {
                self.cancel_active(CaptureErrorCode::CaptureCancelled, "stage_expired");
            }
            return;
        }
        let elapsed = active.elapsed(self.now());
        if active.phase == CapturePhase::WaitingForFirstCallback
            && elapsed >= self.policy.first_callback_timeout
        {
            self.cancel_active(
                CaptureErrorCode::FirstCallbackTimeout,
                "first_callback_timeout",
            );
            return;
        }
        let second = elapsed.as_secs();
        if active.phase == CapturePhase::Recording && second > active.last_progress_second {
            let callbacks = active.buffer.stats().0;
            if callbacks == active.previous_callbacks
                && self.backend.missing(active.endpoint.as_ref())
                && callbacks == active.buffer.stats().0
            {
                self.interrupt();
                return;
            }
            self.active.as_mut().unwrap().previous_callbacks = callbacks;
        }
        let Some(active) = self.active.as_ref() else {
            return;
        };
        // A live dictation that failed for good ends its capture, once that can be sealed. The
        // error then shows where a finished recording would show its text.
        let is_over = active.live().is_some_and(|live| live.capture_over())
            && active.phase == CapturePhase::Recording
            && elapsed >= self.policy.minimum_capture_duration
            && active.buffer.stats().1 >= self.policy.minimum_sample_count;
        if is_over || elapsed >= self.policy.maximum_capture_duration {
            let request = StopCapture {
                owner: active.reservation.owner.clone(),
                intent_id: active.reservation.intent_id.clone(),
                session_id: active.session_id.clone(),
            };
            let _ = self.stop(request);
            return;
        }
        if let Some(active) = self.active.as_mut() {
            if active.phase == CapturePhase::Recording && second > active.last_progress_second {
                active.last_progress_second = second;
                self.emit_active("recording_progress", None, None);
            }
        }
    }

    pub(super) fn confirm_recopy(
        &mut self,
        generation: u64,
        intent_id: &str,
        session_id: Option<&str>,
    ) -> bool {
        let Some(session_id) = session_id else {
            // The gate revoked this exact reservation before attach_session could win.
            self.emit_cancelled_start(intent_id, None, "recopy_gesture");
            return true;
        };
        if self.active.as_ref().is_some_and(|active| {
            active.reservation.generation == generation
                && active.reservation.intent_id == intent_id
                && active.session_id == session_id
        }) {
            self.cancel_active(CaptureErrorCode::CaptureCancelled, "recopy_gesture");
        }
        // Begin or a live drain can observe revocation first. Only successful
        // teardown of this generation counts, never the absence of a stream.
        self.cancelled_generation
            .take_if(|value| *value == generation)
            .is_some()
    }

    pub(super) fn cancel_request(&mut self, request: CancelCapture) {
        let should_cancel = self.active.as_ref().is_some_and(|active| {
            active.reservation.owner == request.owner
                && active.reservation.intent_id == request.intent_id
                && request
                    .session_id
                    .as_deref()
                    .is_none_or(|id| id == active.session_id)
        });
        if should_cancel {
            self.cancel_active(CaptureErrorCode::CaptureCancelled, request.reason);
        }
    }

    pub(super) fn cleanup_owner(&mut self, owner: TrustedCaptureOwner) {
        self.gate.cancel_owner(&owner);
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.reservation.owner == owner)
        {
            self.cancel_active(CaptureErrorCode::CaptureCancelled, "owner_exit");
        }
        self.artifacts.discard_owner(&owner);
    }

    pub(super) fn cancel_active(&mut self, mut code: CaptureErrorCode, outcome: &'static str) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        let discarded = self
            .artifacts
            .discard(&active.reservation.owner, &active.artifact_id)
            .is_ok();
        if let Some(live) = active.live() {
            live.cancel();
        }
        if code == CaptureErrorCode::CaptureCancelled
            && self.gate.is_recopy(active.reservation.generation)
        {
            // The second press hides its own discard but never a fault of the device.
            drop_stream(&mut active, outcome);
            if let Some(fault) = active.fault() {
                active.interrupted = true;
                code = fault;
            }
        }
        self.gate.release(active.reservation.generation);
        self.last_error = Some(code);
        self.emit_terminal(&active, outcome, Some(code), CapturePhase::Idle);
        if let Some(observer) = active.diagnostics.as_ref() {
            emit_device_snapshot(observer, "before_cancel");
        }
        drop_stream(&mut active, outcome);
        if code == CaptureErrorCode::CaptureCancelled && discarded && active.fault().is_none() {
            self.cancelled_generation = Some(active.reservation.generation);
        }
        if let Some(observer) = active.diagnostics {
            observer.shutdown();
        }
    }
}
