use super::setup::*;
use super::telemetry::*;
use super::*;
use crate::audio::artifacts::BundleIdentity;

struct CapturePreparation {
    buffer: CaptureBuffer,
    diagnostics: Option<crate::microphone_diagnostics::MicrophoneDiagnostics>,
    device_observer: Option<crate::audio::device_observation::DefaultInputDeviceObserver>,
}

struct PlayedCapture<Stream> {
    microphone_fallback: bool,
    processing: crate::audio::processing::Processing,
    opened: super::super::backend::OpenedCapture<Stream>,
    preparation: CapturePreparation,
    started_at: Instant,
}

impl<Backend: CaptureBackend> AudioActor<Backend> {
    pub(super) fn begin(
        &mut self,
        reservation: CaptureReservation,
    ) -> Result<CaptureSessionMetadata, CaptureError> {
        let session_id = self.initialize_reservation(&reservation)?;
        let artifact_id = uuid::Uuid::new_v4().to_string();
        if let Err(error) = self.artifacts.create(
            BundleIdentity {
                route: reservation.route.clone(),
                replacements: reservation.replacements.clone(),
                owner: reservation.owner.clone(),
                artifact_id: artifact_id.clone(),
                session_id: session_id.clone(),
                intent_id: reservation.intent_id.clone(),
                purpose: reservation.purpose,
            },
            self.now(),
        ) {
            self.fail_start(&reservation, None, error.clone());
            return Err(error);
        }
        if let Some(drafts) = &reservation.drafts {
            drafts.name(&session_id, &artifact_id);
        }
        let preparation = self.prepare_capture(&reservation, &session_id);
        let played = match self.open_and_play(&reservation, preparation) {
            Ok(played) => played,
            Err((error, stream_failed)) => {
                let discarded = self
                    .artifacts
                    .discard(&reservation.owner, &artifact_id)
                    .is_ok();
                if error.code == CaptureErrorCode::CaptureCancelled {
                    self.emit_cancelled_start(
                        &reservation.intent_id,
                        Some(session_id),
                        "cancelled_during_start",
                    );
                    if discarded && !stream_failed {
                        self.cancelled_generation = Some(reservation.generation);
                    }
                }
                return Err(error);
            }
        };
        self.activate_capture(reservation, session_id, artifact_id, played);
        self.wait_for_first_callback()
    }

    fn initialize_reservation(
        &mut self,
        reservation: &CaptureReservation,
    ) -> Result<String, CaptureError> {
        if !self.gate.is_current(reservation.generation) {
            self.gate.release(reservation.generation);
            return Err(CaptureError::new(
                CaptureErrorCode::CaptureCancelled,
                "begin",
            ));
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        self.gate.attach_session(reservation, &session_id)?;
        self.gate
            .set_phase(reservation.generation, CapturePhase::Opening);
        self.emit_reservation(reservation, "opening", None);
        Ok(session_id)
    }

    fn prepare_capture(
        &mut self,
        reservation: &CaptureReservation,
        session_id: &str,
    ) -> CapturePreparation {
        let diagnostics = start_diagnostics(reservation, session_id);
        CapturePreparation {
            buffer: self.capture_buffer(reservation, diagnostics.as_ref()),
            diagnostics,
            device_observer: None,
        }
    }

    fn capture_buffer(
        &self,
        reservation: &CaptureReservation,
        diagnostics: Option<&crate::microphone_diagnostics::MicrophoneDiagnostics>,
    ) -> CaptureBuffer {
        CaptureBuffer::new(CaptureBufferContext {
            generation: reservation.generation,
            gate: Arc::clone(&self.gate),
            events: self.backend_event_sender.clone(),
            diagnostics: diagnostics.map(|observer| observer.callback()),
        })
    }

    fn open_and_play(
        &mut self,
        reservation: &CaptureReservation,
        mut preparation: CapturePreparation,
    ) -> Result<PlayedCapture<Backend::Stream>, (CaptureError, bool)> {
        let preferred = reservation.microphone_input.as_deref();
        let input = match preferred {
            Some(id) => self
                .backend
                .resolve(id)
                .inspect_err(|error| {
                    self.fail_start(reservation, preparation.diagnostics.take(), error.clone());
                })
                .map_err(|error| (error, false))?,
            None => None,
        };
        let mut fallback = preferred.is_some() && input.is_none();
        let mut attempt = self.attempt(reservation, &mut preparation, input);
        if let (Some(id), Err(error)) = (preferred, &attempt) {
            // A timeout can also be DeviceUnavailable. Only a fresh, successful
            // enumeration can confirm removal. Never retry after accepting PCM.
            if !fallback
                && matches!(
                    error.code,
                    CaptureErrorCode::DeviceUnavailable | CaptureErrorCode::StreamInvalidated
                )
                && self.gate.is_current(reservation.generation)
                && preparation.buffer.retire_empty()
                && matches!(self.backend.resolve(id), Ok(None))
            {
                fallback = true;
                preparation.device_observer.take();
                // The reservation generation stays the same. Replace the queue
                // so even a late callback cannot advance or fail the retry.
                let (sender, receiver) = std::sync::mpsc::sync_channel(32);
                #[cfg(test)]
                {
                    *self.injected_events.lock().unwrap() = sender.clone();
                }
                (self.backend_event_sender, self.backend_events) = (sender, receiver);
                preparation.buffer =
                    self.capture_buffer(reservation, preparation.diagnostics.as_ref());
                attempt = self.attempt(reservation, &mut preparation, None);
            }
        }
        match attempt {
            Ok((opened, processing, started_at)) => Ok(PlayedCapture {
                microphone_fallback: fallback,
                processing,
                opened,
                preparation,
                started_at,
            }),
            Err(error) => {
                if error.code != CaptureErrorCode::CaptureCancelled {
                    self.fail_start(reservation, preparation.diagnostics.take(), error.clone());
                }
                // A revoked startup still reports cancellation. A latched fault denies
                // the stronger proof required for repeat, even after stream drop.
                let failed = matches!(
                    preparation.buffer.latched_event(),
                    Some(BackendEvent::StreamError(..))
                );
                Err((error, failed))
            }
        }
    }

    fn attempt(
        &mut self,
        reservation: &CaptureReservation,
        preparation: &mut CapturePreparation,
        input: Option<Backend::Input>,
    ) -> Result<
        (
            super::super::backend::OpenedCapture<Backend::Stream>,
            crate::audio::processing::Processing,
            Instant,
        ),
        CaptureError,
    > {
        if !self.gate.is_current(reservation.generation) {
            return self.drop_late_stream(reservation, preparation, None, "resolve");
        }
        let opened = self.backend.open(input, preparation.buffer.clone())?;
        if opened.sample_rate == 0 || opened.channel_count == 0 {
            return Err(CaptureError::new(
                CaptureErrorCode::DeviceConfigFailed,
                "input_format",
            ));
        }
        preparation
            .buffer
            .configure(opened.sample_rate, opened.channel_count, &self.policy)?;
        emit_opened(preparation.diagnostics.as_ref(), &opened);
        if !self.gate.is_current(reservation.generation) {
            return self.drop_late_stream(reservation, preparation, Some(opened.stream), "open");
        }
        let route = reservation.route.as_ref();
        let processing = crate::audio::processing::Processing::new(
            crate::audio::processing::Wanted {
                isolated: route.is_some_and(|route| route.voice_isolation),
                live: reservation.live.as_ref(),
                keep: route.is_some_and(|route| route.has_fallback()),
            },
            opened.sample_rate,
            opened.channel_count,
            &self.policy,
        );
        if !self.gate.is_current(reservation.generation) {
            return self.drop_late_stream(reservation, preparation, Some(opened.stream), "prepare");
        }
        let processing = processing?;
        preparation.device_observer = start_device_observation(
            reservation,
            preparation.diagnostics.as_ref(),
            self.backend_event_sender.clone(),
        );
        let started_at = self.now();
        if let Some(live) = &reservation.live {
            // The time after the limit runs from the same moment as the limit itself.
            live.start(self.policy.maximum_capture_duration);
        }
        if let Some(observer) = preparation.diagnostics.as_ref() {
            observer.mark_play_started();
        }
        if !self.gate.is_current(reservation.generation) {
            return self.drop_late_stream(
                reservation,
                preparation,
                Some(opened.stream),
                "before_play",
            );
        }
        self.backend.play(&opened.stream)?;
        emit_played(preparation.diagnostics.as_ref());
        if !self.gate.is_current(reservation.generation) {
            return self.drop_late_stream(reservation, preparation, Some(opened.stream), "play");
        }
        Ok((opened, processing, started_at))
    }

    fn drop_late_stream<T>(
        &mut self,
        reservation: &CaptureReservation,
        preparation: &mut CapturePreparation,
        stream: Option<Backend::Stream>,
        stage: &'static str,
    ) -> Result<T, CaptureError> {
        emit_stream_drop(preparation.diagnostics.as_ref(), "cancelled_during_start");
        drop(stream);
        emit_stream_dropped(preparation.diagnostics.as_ref());
        if let Some(observer) = preparation.diagnostics.take() {
            observer.shutdown();
        }
        self.gate.release(reservation.generation);
        Err(CaptureError::new(CaptureErrorCode::CaptureCancelled, stage))
    }

    fn activate_capture(
        &mut self,
        reservation: CaptureReservation,
        session_id: String,
        artifact_id: String,
        played: PlayedCapture<Backend::Stream>,
    ) {
        self.gate.set_phase(
            reservation.generation,
            CapturePhase::WaitingForFirstCallback,
        );
        self.active = Some(ActiveCapture {
            endpoint: played.opened.endpoint,
            previous_callbacks: 0,
            interrupted: false,
            sealed_at: None,
            microphone_fallback: played.microphone_fallback,
            reservation,
            session_id,
            phase: CapturePhase::WaitingForFirstCallback,
            stream: Some(played.opened.stream),
            buffer: played.preparation.buffer,
            meter: None,
            pending: None,
            segmenter: played.processing,
            artifact_id,
            stored_segment_count: 0,
            sample_rate: played.opened.sample_rate,
            channel_count: played.opened.channel_count,
            sample_format: played.opened.sample_format,
            capture_started_at: played.started_at,
            staged: None,
            last_progress_second: 0,
            diagnostics: played.preparation.diagnostics,
            device_observer: played.preparation.device_observer,
        });
        self.emit_active("play_returned", None, None);
    }

    pub(super) fn wait_for_first_callback(
        &mut self,
    ) -> Result<CaptureSessionMetadata, CaptureError> {
        let deadline = Instant::now() + self.policy.first_callback_timeout;
        loop {
            self.retire_invalid_diagnostics();
            let generation = self
                .active
                .as_ref()
                .map(|active| active.reservation.generation);
            if generation.is_none_or(|value| !self.gate.is_current(value)) {
                self.cancel_active(
                    CaptureErrorCode::CaptureCancelled,
                    "cancelled_before_callback",
                );
                return Err(CaptureError::new(
                    CaptureErrorCode::CaptureCancelled,
                    "first_callback",
                ));
            }
            if let Some(result) = self.drain_backend_events() {
                return result.map_err(|code| CaptureError::new(code, "first_callback"));
            }
            if Instant::now() >= deadline {
                self.cancel_active(
                    CaptureErrorCode::FirstCallbackTimeout,
                    "first_callback_timeout",
                );
                return Err(CaptureError::new(
                    CaptureErrorCode::FirstCallbackTimeout,
                    "first_callback",
                ));
            }
            match self.backend_events.recv_timeout(Duration::from_millis(20)) {
                Ok(event) => {
                    if let Some(result) = self.handle_backend_event(event) {
                        return result.map_err(|code| CaptureError::new(code, "first_callback"));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(CaptureError::new(
                        CaptureErrorCode::CoordinatorUnavailable,
                        "first_callback",
                    ));
                }
            }
        }
    }

    pub(super) fn mark_callback_observed(&mut self) -> CaptureSessionMetadata {
        let metadata = {
            let active = self
                .active
                .as_mut()
                .expect("active capture exists while awaiting callback");
            active.phase = CapturePhase::Recording;
            if active.reservation.owner.as_str() == "overlay" {
                let reservation = &active.reservation;
                // A WASAPI default input follows route changes. Only a successfully
                // opened, explicitly selected endpoint is pinned on Windows.
                let pinned = !cfg!(windows)
                    || (reservation.microphone_input.is_some() && !active.microphone_fallback);
                if reservation.sound_volume != 0
                    && pinned
                    && self.gate.is_current(reservation.generation)
                    && active.buffer.stats().1 > 0
                    && !matches!(
                        active.buffer.latched_event(),
                        Some(BackendEvent::StreamError(..))
                    )
                {
                    if let Some(input) = active.endpoint.as_ref() {
                        self.gate.sounds.submit(
                            reservation.generation,
                            reservation.sound_volume,
                            Some(input.clone()),
                        );
                    }
                }
                active.meter = self
                    .level_sink
                    .as_ref()
                    .map(|_| level::Meter::new(active.sample_rate, active.channel_count));
            }
            self.gate
                .set_phase(active.reservation.generation, CapturePhase::Recording);
            CaptureSessionMetadata {
                microphone_fallback: active.microphone_fallback,
                live_confirmation_required: active.live().is_some()
                    || active
                        .reservation
                        .drafts
                        .as_ref()
                        .is_some_and(|drafts| drafts.begin()),
                session_id: active.session_id.clone(),
                intent_id: active.reservation.intent_id.clone(),
                purpose: active.reservation.purpose,
                phase: active.phase,
                sample_rate: active.sample_rate,
                channel_count: active.channel_count,
                sample_format: active.sample_format,
            }
        };
        // A live dictation starts here. A recorded one starts with its first finished piece.
        let live = self
            .active
            .as_ref()
            .filter(|active| active.live().is_some());
        let artifact_id = live.map(|active| active.artifact_id.clone());
        self.emit_active("first_callback", None, artifact_id.as_deref());
        if let Some(observer) = self
            .active
            .as_ref()
            .and_then(|active| active.diagnostics.as_ref())
        {
            emit_device_snapshot(observer, "first_callback");
        }
        metadata
    }

    pub(super) fn stage(
        &mut self,
        request: StopCapture,
        may_act: impl FnOnce() -> bool,
    ) -> Result<(), CaptureError> {
        // A fault or a limit that is already due ends the recording the ordinary way.
        self.process_backend_events();
        self.enforce_deadlines();
        let mut active = self.take_matching_capture(&request)?;
        if !self.gate.stage(active.reservation.generation, may_act) {
            self.active = Some(active);
            return Err(CaptureError::new(
                CaptureErrorCode::InvalidReservation,
                "stage",
            ));
        }
        if active.staged.is_some() {
            self.active = Some(active);
            return Ok(());
        }
        active.meter = None;
        let now = self.now();
        active.staged = Some(Staged {
            duration: active.elapsed(now),
            expires_at: now + STAGE_LIMIT,
        });
        finish_stream(&mut active);
        self.active = Some(active);
        // Closing the stream can bring up a fault that ends the recording.
        self.process_backend_events();
        if self.active.is_none() {
            return Err(CaptureError::new(
                CaptureErrorCode::SessionNotFound,
                "stage",
            ));
        }
        Ok(())
    }

    pub(super) fn stop(
        &mut self,
        request: StopCapture,
    ) -> Result<AudioArtifactMetadata, CaptureError> {
        let stopped_at = std::time::Instant::now();
        if let Some(metadata) =
            self.artifacts
                .find_session(&request.owner, &request.session_id, &request.intent_id)
        {
            return Ok(metadata);
        }
        if (self.active.as_ref()).is_some_and(|active| active.staged.is_some()) {
            // A commit can come after its stage expired and before the next look at that.
            self.enforce_deadlines();
        }
        let mut active = self.take_matching_capture(&request)?;
        self.gate
            .set_phase(active.reservation.generation, CapturePhase::Stopping);
        active.meter = None;
        active.interrupted |= matches!(
            active.buffer.latched_event(),
            Some(BackendEvent::StreamError(..))
        );
        if let Some(live) = active.live() {
            // The drain time runs from here, whatever closing the stream still takes.
            live.stop();
        }
        self.emit_terminal(&active, "stop_requested", None, CapturePhase::Stopping);
        let duration = active.elapsed(self.now());
        finish_stream(&mut active);
        if !active.interrupted
            && matches!(
                active.buffer.latched_event(),
                Some(BackendEvent::StreamError(..))
            )
        {
            active.interrupted = true;
            self.emit_terminal(&active, "capture_interrupted", None, CapturePhase::Stopping);
        }
        let result = self.finish_audio(&mut active, duration, stopped_at);
        let sample_count = active.buffer.stats().1;
        let duration_ms = active.duration_ms();
        let bytes = active
            .segmenter
            .segments()
            .iter()
            .filter_map(|segment| segment.bytes.as_ref())
            .map(|bytes| bytes.len())
            .sum();
        self.finish_diagnostics(
            active.diagnostics.take(),
            capture_metrics(duration_ms, sample_count, bytes, active.channel_count),
        );
        // Diagnostics can outlive a cancellation. Check again immediately before
        // releasing the generation and publishing its sealed artifact.
        let reservation = &active.reservation;
        let completion = reservation.sound_volume != 0
            && reservation.owner.as_str() == "overlay"
            && active.phase == CapturePhase::Recording
            && !active.interrupted
            && result.as_ref().err().is_none_or(|error| {
                matches!(
                    error.code,
                    CaptureErrorCode::LowSignal | CaptureErrorCode::RecordingTooShort
                )
            });
        let result = if self
            .gate
            .release_current(reservation.generation, completion)
        {
            if completion {
                self.gate
                    .sounds
                    .submit(reservation.generation, reservation.sound_volume, None);
            }
            result
        } else {
            // A second press that took this recording away does not hide a fault of the device.
            let fault = active
                .fault()
                .filter(|_| self.gate.is_recopy(active.reservation.generation));
            Err(CaptureError::new(
                fault.unwrap_or(CaptureErrorCode::CaptureCancelled),
                "stop",
            ))
        };
        match result {
            Ok(metadata) => {
                #[cfg(target_os = "macos")]
                crate::services::performance::mark_stop(stopped_at, duration_ms);
                self.emit_terminal(&active, "artifact_created", None, CapturePhase::Idle);
                Ok(metadata)
            }
            Err(mut error) => {
                if let Some(live) = active.live() {
                    live.cancel();
                }
                if active.interrupted && error.code != CaptureErrorCode::CaptureCancelled {
                    error.stage = "interruption";
                }
                let _ = self
                    .artifacts
                    .discard(&active.reservation.owner, &active.artifact_id);
                self.last_error = Some(error.code);
                self.emit_terminal(&active, "stop_failed", Some(error.code), CapturePhase::Idle);
                Err(error)
            }
        }
    }

    fn finish_audio(
        &mut self,
        active: &mut ActiveCapture<Backend::Stream>,
        duration: Duration,
        stopped_at: std::time::Instant,
    ) -> Result<AudioArtifactMetadata, CaptureError> {
        if let Some(fault) = active.fault().filter(|_| active.live().is_some()) {
            // The provider heard only a part, so there is nothing to offer for a recovery.
            return Err(CaptureError::new(fault, "interruption"));
        }
        let samples = active.buffer.stats().1;
        if duration < self.policy.minimum_capture_duration
            || samples < self.policy.minimum_sample_count
        {
            return Err(CaptureError::new(
                CaptureErrorCode::RecordingTooShort,
                "stop",
            ));
        }
        // The actor may still own an earlier batch. Consume it before taking the
        // callback queue one final time, after the stream has stopped.
        if active.pending.is_some() {
            self.drain_active(active)?;
        }
        self.drain_active(active)?;
        self.check_generation(active)?;
        active.segmenter.finish()?;
        self.check_generation(active)?;
        self.store_segments(active)?;
        self.check_generation(active)?;
        // Only the provider can say whether a live recording held speech.
        if active.live().is_none()
            && active
                .segmenter
                .segments()
                .iter()
                .all(|segment| segment.bytes.is_none())
        {
            return Err(CaptureError::new(CaptureErrorCode::LowSignal, "stop"));
        }
        active.sealed_at = Some(Instant::now());
        self.artifacts.seal(
            &active.reservation.owner,
            &active.artifact_id,
            active.duration_ms(),
            stopped_at,
            active.interrupted,
            self.now(),
        )
    }

    pub(super) fn drain_active(
        &mut self,
        active: &mut ActiveCapture<Backend::Stream>,
    ) -> Result<(), CaptureError> {
        self.check_generation(active)?;
        let mut blocks = match active.pending.take() {
            Some(pending) => pending,
            None => {
                let blocks = active.buffer.take()?;
                if let Some(live) = active.live().filter(|_| active.buffer.stats().2 > 0) {
                    live.lose();
                }
                if let Some(meter) = &mut active.meter {
                    meter.measure(&blocks, self.now());
                }
                blocks
            }
        };
        // A short live batch leaves room for commands and deadline checks. DrainedPcmBlocks
        // owns the outstanding pool reservation and recycles leftovers on every exit.
        let protected = active.segmenter.protected();
        let rate = active.sample_rate as usize * usize::from(active.channel_count);
        let mut budget = if protected && active.stream.is_some() {
            rate.div_ceil(10)
        } else {
            usize::MAX
        };
        for block in blocks.by_ref() {
            let chunk_size = if protected {
                rate.div_ceil(32)
            } else {
                block.len()
            };
            let result = block.chunks(chunk_size).try_for_each(|samples| {
                self.check_generation(active)?;
                active.segmenter.push(samples)
            });
            budget = budget.saturating_sub(block.len());
            active.buffer.recycle(block)?;
            result?;
            self.check_generation(active)?;
            self.store_segments(active)?;
            if budget == 0 {
                break;
            }
        }
        if !blocks.is_empty() {
            active.pending = Some(blocks);
        }
        Ok(())
    }

    fn check_generation(
        &self,
        active: &ActiveCapture<Backend::Stream>,
    ) -> Result<(), CaptureError> {
        if self.gate.is_current(active.reservation.generation) {
            Ok(())
        } else {
            Err(CaptureError::new(
                CaptureErrorCode::CaptureCancelled,
                "process",
            ))
        }
    }

    fn store_segments(
        &mut self,
        active: &mut ActiveCapture<Backend::Stream>,
    ) -> Result<(), CaptureError> {
        let pending = &active.segmenter.segments()[active.stored_segment_count..];
        if pending.is_empty() {
            return Ok(());
        }
        for segment in pending {
            self.artifacts.append(
                &active.reservation.owner,
                &active.artifact_id,
                segment.clone(),
                self.now(),
            )?;
            active.stored_segment_count = segment.ordinal as usize + 1;
        }
        Ok(())
    }

    fn take_matching_capture(
        &mut self,
        request: &StopCapture,
    ) -> Result<ActiveCapture<Backend::Stream>, CaptureError> {
        let Some(active) = self.active.take() else {
            return Err(CaptureError::new(CaptureErrorCode::SessionNotFound, "stop"));
        };
        let matches = active.reservation.owner == request.owner
            && active.reservation.intent_id == request.intent_id
            && active.session_id == request.session_id;
        if matches {
            Ok(active)
        } else {
            self.active = Some(active);
            Err(CaptureError::new(CaptureErrorCode::InvalidOwner, "stop"))
        }
    }
}
