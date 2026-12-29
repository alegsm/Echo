use crate::services::repeat_paste::{
    Claim, FirstPress, Gesture, Outcome, RepeatPaste, RepeatPlatform, Staging,
};
use serde::Deserialize;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};
use tauri::{State, WebviewWindow};

use super::stt::segments::{
    abandon_live, confirm_live, key_at_start, prepare_drafts, prepare_live, revoke_superseded,
    CaptureDictations,
};
use crate::audio::{
    AudioArtifactMetadata, CancelCapture, CaptureError, CaptureErrorCode, CaptureIntent,
    CapturePhase, CapturePurpose, CaptureReservation, CaptureSessionMetadata, DesktopAudioCapture,
    StopCapture, TrustedCaptureOwner,
};
use crate::services::dictation::SttJobErrorCode;
use crate::services::polish::{Correction, Instructions, Polish};
use crate::services::runtime::EchoRuntime;
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::storage::UsageCorrection;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAudioCaptureRequest {
    #[serde(default)]
    arm_repeat: bool,
    purpose: CapturePurpose,
    intent_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopAudioCaptureRequest {
    session_id: String,
    intent_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelAudioCaptureRequest {
    intent_id: String,
    session_id: Option<String>,
    reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfirmLiveDictationRequest {
    intent_id: String,
    session_id: String,
}

pub(super) struct PendingCapture {
    intent_id: String,
    purpose: CapturePurpose,
    pub(super) reservation: CaptureReservation,
}

#[tauri::command]
pub async fn list_microphone_inputs(
    window: WebviewWindow,
) -> Result<Vec<crate::audio::inputs::MicrophoneInput>, String> {
    list_inputs_for(&window).await
}

async fn list_inputs_for<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
) -> Result<Vec<crate::audio::inputs::MicrophoneInput>, String> {
    super::window_authorization::require_dashboard(window)?;
    tauri::async_runtime::spawn_blocking(crate::audio::inputs::list)
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| "microphone_inventory_unavailable".into())
}

#[tauri::command]
pub async fn start_audio_capture(
    request: StartAudioCaptureRequest,
    window: WebviewWindow,
    capture: State<'_, DesktopAudioCapture>,
    app: tauri::AppHandle,
) -> Result<CaptureSessionMetadata, CaptureError> {
    let first = request.arm_repeat.then(|| FirstPress::now(&app));
    start_capture_with(
        &request,
        &window,
        &capture,
        app,
        first,
        async |pending, capture| {
            #[cfg(target_os = "macos")]
            {
                crate::services::performance::mark_start();
                crate::services::overlay_recycle::note_dictation();
            }
            // The overlay is still compact, so position_overlay will not raise it yet.
            super::overlay_position::keep_on_top(&window);
            authorize_capture(pending, capture).await
        },
    )
    .await
}

/// Refuses a capture while Hosted has no usable model, before Echo asks for the microphone.
fn require_chosen_model<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), CaptureError> {
    use tauri::{Emitter, Manager};
    let runtime = app.try_state::<EchoRuntime>();
    let loaded = runtime
        .as_ref()
        .and_then(|runtime| runtime.needs_hosted_model());
    let unchosen = match loaded {
        Some(unchosen) => unchosen,
        // The runtime holds no settings yet, so the committed row decides.
        None => {
            let saved = app
                .state::<crate::storage::EchoStorage>()
                .read_settings()
                .map_err(|_| {
                    CaptureError::new(CaptureErrorCode::CoordinatorUnavailable, "settings")
                })?;
            if let Some(runtime) = &runtime {
                let _ = runtime.replace_persisted_settings(saved.revision, &saved.settings);
            }
            saved.settings.needs_hosted_model()
        }
    };
    if !unchosen {
        return Ok(());
    }
    if let Some(refusal) = runtime.and_then(|runtime| runtime.refuse_unchosen_model()) {
        let _ = app.emit("echo-desktop-state", refusal);
    }
    Err(CaptureError::new(
        CaptureErrorCode::HostedModelRequired,
        "settings",
    ))
}

async fn start_capture_with<R: tauri::Runtime>(
    request: &StartAudioCaptureRequest,
    window: &WebviewWindow<R>,
    capture: &DesktopAudioCapture,
    app: tauri::AppHandle<R>,
    first: Option<FirstPress<'_>>,
    authorize: impl AsyncFnOnce(&PendingCapture, &DesktopAudioCapture) -> Result<(), CaptureError>,
) -> Result<CaptureSessionMetadata, CaptureError> {
    use tauri::Manager;
    validate_purpose_owner(&trusted_owner(window), request.purpose)?;
    let models = app
        .state::<std::sync::Arc<crate::services::local_models::LocalModels>>()
        .inner()
        .clone();
    let activity = models
        .engine
        .admit(None)
        .map_err(|_| unavailable("destination"))?;
    require_chosen_model(&app)?;
    let mut pending = prepare_capture(request, window, capture, first)?;
    revoke_superseded(&app);
    let cancelled = || CaptureError::new(CaptureErrorCode::CaptureCancelled, "permission");
    // Only a cancellation can have taken the reservation away already.
    capture
        .hold_permission(&pending.reservation, activity.clone())
        .map_err(|_| cancelled())?;
    authorize(&pending, capture).await?;
    if !capture.is_current(&pending.reservation) {
        return Err(cancelled());
    }
    if models.engine.status().model_id.is_some() {
        if let Some(dictations) = app.try_state::<CaptureDictations>() {
            dictations.yield_parakeet(capture).await;
        }
    }
    let handle = app.clone();
    let frozen = tauri::async_runtime::spawn_blocking(move || {
        let app = handle;
        let storage = app.state::<crate::storage::EchoStorage>();
        // Noted under the storage lock, so a key that is removed and found again in between cannot
        // pass for the one these settings name.
        let (current, saved_key) = storage
            .read_settings_with(|settings| key_at_start(&app, settings))
            .map_err(|_| CaptureErrorCode::CoordinatorUnavailable)?;
        let mut settings = current.settings;
        let microphone_input = settings.microphone_input.take();
        let sound_volume = if settings.recording_sounds {
            settings.recording_sound_volume
        } else {
            0
        };
        let mut route = super::stt::settings::freeze_settings(
            settings,
            &models,
            app.try_state::<crate::services::apple_speech::AppleSpeech>()
                .as_deref(),
        )
        .map_err(|error| match error.code {
            SttJobErrorCode::HostedModelRequired => CaptureErrorCode::HostedModelRequired,
            _ => CaptureErrorCode::CoordinatorUnavailable,
        })?;
        let polish = app.try_state::<Polish>();
        let mut active = false;
        route.correction = polish.as_ref().and_then(|polish| {
            Correction::at_start(polish, || {
                active = true;
                Instructions::selected(storage.polish_preferences().ok()?)
            })
        });
        route.usage.correction = match (&polish, &route.correction) {
            (Some(_), None) if active => UsageCorrection::Skipped,
            (Some(_), None) => UsageCorrection::Disabled,
            // Until it is asked, a local model has cost nothing.
            (Some(_), Some(correction)) if correction.is_local() => UsageCorrection::Skipped,
            _ => UsageCorrection::Unknown,
        };
        route.activity = activity;
        // A live recording carries its key in `prepare_live` and never sends pieces.
        route.saved_key = saved_key.filter(|_| !route.live);
        Ok((
            std::sync::Arc::new(route),
            saved_key,
            storage.replacement_matcher(),
            microphone_input,
            sound_volume,
        ))
    })
    .await
    .unwrap_or(Err(CaptureErrorCode::CoordinatorUnavailable));
    let (route, saved_key, matcher, microphone_input, sound_volume) = match frozen {
        Ok(frozen) => frozen,
        Err(code) => {
            capture.cancel_start(&pending.reservation, "settings_unavailable");
            return Err(CaptureError::new(code, "settings"));
        }
    };
    pending.reservation.sound_volume = sound_volume;
    pending.reservation.microphone_input = microphone_input;
    pending.reservation.route = Some(route);
    pending.reservation.replacements = matcher;
    #[cfg(test)]
    if let Some(once) = app.try_state::<OnceFrozen>() {
        let act = once.0.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
    }
    pending.reservation.live = prepare_live(&app, &pending.reservation, saved_key);
    pending.reservation.drafts = prepare_drafts(&app, &pending.reservation);
    let begun = begin_capture(pending, capture).await;
    if begun.is_err() {
        abandon_live(&app, &request.intent_id);
    }
    begun
}

/// What the app of one test does once, after the settings and the key of a recording were frozen
/// and before `prepare_live` is called.
#[cfg(test)]
#[derive(Default)]
pub(super) struct OnceFrozen(pub std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>);

/// Starts a capture for an overlay that knows at once that its key press dictates.
#[cfg(test)]
pub(super) async fn start_fixture_capture(
    window: &WebviewWindow<tauri::test::MockRuntime>,
    intent_id: &str,
) -> Result<CaptureSessionMetadata, CaptureError> {
    use tauri::Manager;
    let session = start_undecided_capture(window, intent_id, async |_, _| Ok(())).await?;
    if session.live_confirmation_required {
        confirm_live(window.app_handle(), intent_id, &session.session_id)?;
    }
    Ok(session)
}

/// Starts a capture and leaves the key press undecided. `authorize` stands for the microphone
/// permission.
#[cfg(test)]
pub(super) async fn start_undecided_capture(
    window: &WebviewWindow<tauri::test::MockRuntime>,
    intent_id: &str,
    authorize: impl AsyncFnOnce(&PendingCapture, &DesktopAudioCapture) -> Result<(), CaptureError>,
) -> Result<CaptureSessionMetadata, CaptureError> {
    start_pressed_capture(window, intent_id, None, authorize).await
}

/// The same for a `first` press that a second one can follow.
#[cfg(test)]
pub(super) async fn start_pressed_capture(
    window: &WebviewWindow<tauri::test::MockRuntime>,
    intent_id: &str,
    first: Option<FirstPress<'_>>,
    authorize: impl AsyncFnOnce(&PendingCapture, &DesktopAudioCapture) -> Result<(), CaptureError>,
) -> Result<CaptureSessionMetadata, CaptureError> {
    use tauri::Manager;
    start_capture_with(
        &StartAudioCaptureRequest {
            arm_repeat: first.is_some(),
            purpose: CapturePurpose::PushToTalk,
            intent_id: intent_id.into(),
        },
        window,
        &window.state::<DesktopAudioCapture>(),
        window.app_handle().clone(),
        first,
        authorize,
    )
    .await
}

fn prepare_capture(
    request: &StartAudioCaptureRequest,
    window: &WebviewWindow<impl tauri::Runtime>,
    capture: &DesktopAudioCapture,
    first: Option<FirstPress<'_>>,
) -> Result<PendingCapture, CaptureError> {
    use tauri::Manager;
    validate_identifier(&request.intent_id, "intent_id")?;
    let owner = trusted_owner(window);
    validate_purpose_owner(&owner, request.purpose)?;
    let intent = CaptureIntent {
        intent_id: request.intent_id.clone(),
        purpose: request.purpose,
    };
    let reserve = || capture.reserve(owner, intent);
    let reservation = match first {
        Some(first) => RepeatPaste::reserve(window.app_handle(), first, reserve)?,
        None => reserve()?,
    };
    Ok(PendingCapture {
        intent_id: request.intent_id.clone(),
        purpose: request.purpose,
        reservation,
    })
}

async fn authorize_capture(
    pending: &PendingCapture,
    capture: &DesktopAudioCapture,
) -> Result<(), CaptureError> {
    let (capture_path, purpose) = pending.purpose.diagnostic_labels();
    let permission_diagnostics =
        crate::microphone_diagnostic_event::PermissionDiagnostics::start_with_token(
            None,
            crate::microphone_diagnostic_event::CaptureDiagnosticIdentity::new(
                capture_path,
                purpose,
                &pending.intent_id,
            ),
            pending.reservation.diagnostics_token(),
        );
    let initial_permission = crate::platform::microphone_permission_status();
    permission_diagnostics.checked(&initial_permission);
    let permission = if initial_permission == crate::platform::MICROPHONE_PERMISSION_NOT_DETERMINED
    {
        let permission_result =
            tauri::async_runtime::spawn_blocking(crate::platform::request_microphone_permission)
                .await;
        let permission = match permission_result {
            Err(_) => {
                capture.cancel_start(&pending.reservation, "permission_task_failed");
                return Err(unavailable("permission_task"));
            }
            Ok(permission) => permission,
        };
        let permission = match permission {
            Ok(permission) => permission,
            Err(_) => {
                permission_diagnostics.request_failed();
                capture.cancel_start(&pending.reservation, "permission_request_failed");
                return Err(permission_error("unknown", cfg!(target_os = "windows")));
            }
        };
        permission_diagnostics.request_succeeded(&initial_permission, &permission);
        permission
    } else {
        initial_permission
    };
    check_permission(pending, capture, &permission)
}

fn check_permission(
    pending: &PendingCapture,
    capture: &DesktopAudioCapture,
    permission: &str,
) -> Result<(), CaptureError> {
    if !permission_allows_native_capture(permission) {
        capture.cancel_start(&pending.reservation, "permission_unavailable");
        return Err(permission_error(permission, cfg!(target_os = "windows")));
    }
    Ok(())
}

async fn begin_capture(
    pending: PendingCapture,
    capture: &DesktopAudioCapture,
) -> Result<CaptureSessionMetadata, CaptureError> {
    let coordinator = capture.clone();
    let reservation = pending.reservation.clone();
    match tauri::async_runtime::spawn_blocking(move || coordinator.begin(reservation)).await {
        Ok(result) => result,
        Err(_) => {
            capture.cancel_start(&pending.reservation, "begin_task_failed");
            Err(unavailable("begin_task"))
        }
    }
}

/// The overlay decided that the key press of this recording dictates. Until then the audio of a live
/// one waits on this device, and one that is sent in pieces has no drafts.
#[tauri::command]
pub(crate) async fn confirm_live_dictation<R: tauri::Runtime>(
    request: ConfirmLiveDictationRequest,
    window: WebviewWindow<R>,
) -> Result<(), CaptureError> {
    use tauri::Manager;
    if trusted_owner(&window).as_str() != "overlay" {
        return Err(CaptureError::new(CaptureErrorCode::InvalidOwner, "confirm"));
    }
    validate_identifier(&request.intent_id, "intent_id")?;
    validate_identifier(&request.session_id, "session_id")?;
    confirm_live(window.app_handle(), &request.intent_id, &request.session_id)
}

#[derive(serde::Serialize)]
pub struct StopAudioResult {
    #[serde(flatten)]
    artifact: AudioArtifactMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    interruption: Option<super::stt::segments::InterruptionOffer>,
}

#[tauri::command]
pub async fn stop_audio_capture(
    dictations: State<'_, CaptureDictations>,
    request: StopAudioCaptureRequest,
    window: WebviewWindow,
    capture: State<'_, DesktopAudioCapture>,
) -> Result<StopAudioResult, CaptureError> {
    use tauri::Manager;
    validate_identifier(&request.intent_id, "intent_id")?;
    validate_identifier(&request.session_id, "session_id")?;
    if window.label() == "overlay" {
        window
            .state::<RepeatPaste>()
            .revoke(Some(&request.intent_id));
    }
    let coordinator = capture.inner().clone();
    let stop = StopCapture {
        owner: trusted_owner(&window),
        intent_id: request.intent_id,
        session_id: request.session_id,
    };
    let artifact = tauri::async_runtime::spawn_blocking(move || coordinator.stop(stop))
        .await
        .map_err(|_| unavailable("stop_task"))??;
    let interruption = if artifact.interrupted {
        super::window_authorization::require_overlay(&window)
            .map_err(|_| CaptureError::new(CaptureErrorCode::InvalidOwner, "stop"))?;
        Some(dictations.offer(&artifact).ok_or_else(|| {
            CaptureError::new(CaptureErrorCode::ArtifactCapacityReached, "interruption")
        })?)
    } else {
        None
    };
    Ok(StopAudioResult {
        artifact,
        interruption,
    })
}

#[tauri::command]
pub async fn cancel_audio_capture(
    request: CancelAudioCaptureRequest,
    window: WebviewWindow,
    capture: State<'_, DesktopAudioCapture>,
    dictations: State<'_, CaptureDictations>,
    jobs: State<'_, TranscriptionJobs>,
    runtime: State<'_, EchoRuntime>,
) -> Result<(), CaptureError> {
    validate_identifier(&request.intent_id, "intent_id")?;
    if let Some(session_id) = request.session_id.as_deref() {
        validate_identifier(session_id, "session_id")?;
    }
    if window.label() == "overlay" {
        use tauri::Manager;
        window
            .state::<RepeatPaste>()
            .revoke(Some(&request.intent_id));
        if request.reason == "repeat_revoked" {
            return Ok(());
        }
        dictations
            .validate_session(&request.intent_id, request.session_id.as_deref())
            .map_err(|_| CaptureError::new(CaptureErrorCode::InvalidReservation, "cancel"))?;
    }
    let cancel = CancelCapture {
        owner: trusted_owner(&window),
        intent_id: request.intent_id.clone(),
        session_id: request.session_id.clone(),
        reason: cancel_reason(&request.reason),
    };
    if window.label() == "overlay" && request.reason == "repeat_blocked" {
        let runtime = runtime.inner().clone();
        let capture = capture.inner().clone();
        return tauri::async_runtime::spawn_blocking(move || {
            cancel_marking_recopy(
                &runtime,
                &capture,
                None,
                CancelCapture {
                    reason: "recopy_gesture",
                    ..cancel
                },
                || true,
            )
        })
        .await
        .map_err(|_| unavailable("repeat_cancel"))?;
    }
    capture.cancel(cancel)?;
    if window.label() == "overlay" {
        if let Some(job) =
            dictations.cancel_session(&request.intent_id, request.session_id.as_deref())
        {
            let _ = runtime.job_cancelled(job.job_sequence);
        }
        let _ = jobs.cancel(
            "overlay",
            request.session_id.as_deref().unwrap_or("pending"),
            &request.intent_id,
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepeatRequest {
    intent_id: String,
    session_id: Option<String>,
}

/// A gesture in a recording that runs already, or that still starts while no session is known.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GestureRequest {
    action: GestureAction,
    intent_id: String,
    session_id: Option<String>,
    gesture_id: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GestureAction {
    /// The first press went down.
    Arm,
    /// It was a short tap, so it can still become a stop or a repeat.
    Stage,
    /// The second press went down.
    Claim,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum RepeatCall {
    Gesture(GestureRequest),
    /// The second press of the gesture whose first press started the recording.
    First(RepeatRequest),
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub(crate) enum RepeatReply {
    Gesture(Gesture),
    Outcome(Outcome),
}

/// A call that can take a while, because it waits for the microphone to close. It is about one
/// recording already, whatever has the same names later.
pub(super) struct QueuedRepeat {
    intent: String,
    session: Option<String>,
    step: QueuedStep,
}

enum QueuedStep {
    Stage(Staging),
    Claim(Box<Claim>),
}

#[tauri::command]
pub(crate) async fn repeat_paste(
    window: WebviewWindow,
    request: RepeatCall,
) -> Result<RepeatReply, String> {
    use tauri::Manager;
    super::window_authorization::require_overlay(&window)?;
    Ok(repeat_now(window.app_handle().clone(), request).await)
}

pub(super) async fn repeat_now<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    request: RepeatCall,
) -> RepeatReply {
    // The press went down before this call waits for a thread.
    let call = (request, Instant::now());
    let queued = match admit_repeat(&app, call, crate::platform::RepeatFocus::start) {
        Ok(reply) => return reply,
        Err(queued) => queued,
    };
    tauri::async_runtime::spawn_blocking(move || {
        answer_repeat(
            &app,
            queued,
            &crate::platform::TranscriptDeliveryPlatform,
            std::thread::sleep,
            #[cfg(target_os = "macos")]
            |message| log::warn!("{message}"),
        )
    })
    .await
    .unwrap_or(RepeatReply::Outcome(Outcome::Cancelled))
}

/// Takes one call of the overlay that came in at `edge`. It names a recording and never a text or a
/// target. A first press is answered at once, before other work can end or History can change. The
/// other calls get their recording at once and come back for a thread that may block.
pub(super) fn admit_repeat<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    (request, edge): (RepeatCall, Instant),
    observe: impl FnOnce(Instant, Arc<AtomicBool>) -> crate::platform::RepeatFocus,
) -> Result<RepeatReply, QueuedRepeat> {
    use tauri::Manager;
    let (intent, session, gesture) = match request {
        RepeatCall::First(first) => (first.intent_id, first.session_id, None),
        RepeatCall::Gesture(fresh) => (
            fresh.intent_id,
            fresh.session_id,
            Some((fresh.action, fresh.gesture_id)),
        ),
    };
    let names = [
        Some(&intent),
        session.as_ref(),
        gesture.as_ref().map(|(_, id)| id),
    ];
    if (names.into_iter().flatten()).any(|name| validate_identifier(name, "repeat").is_err()) {
        return Ok(RepeatReply::Outcome(Outcome::Cancelled));
    }
    let service = app.state::<RepeatPaste>();
    let capture = app.state::<DesktopAudioCapture>();
    let recording = (intent.as_str(), session.as_deref());
    let (step, refusal) = match &gesture {
        Some((GestureAction::Arm, id)) => {
            let armed = RepeatPaste::arm_fresh(app, recording, id, edge, observe);
            return Ok(RepeatReply::Gesture(armed));
        }
        Some((GestureAction::Stage, id)) => {
            let staging = service.staging(&capture, recording, id, edge);
            let refusal = RepeatReply::Gesture(Gesture::Cancelled);
            (staging.map(QueuedStep::Stage), refusal)
        }
        claiming => {
            let id = claiming.as_ref().map(|(_, id)| id.as_str());
            let refusal = RepeatReply::Outcome(Outcome::Cancelled);
            let claim = service.claim(&capture, recording, id, edge);
            (
                claim.map(|claim| QueuedStep::Claim(Box::new(claim))),
                refusal,
            )
        }
    };
    let Some(step) = step else {
        return Ok(refusal);
    };
    Err(QueuedRepeat {
        intent,
        session,
        step,
    })
}

/// Blocking. Answers a call that `admit_repeat` gave back.
pub(super) fn answer_repeat<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    queued: QueuedRepeat,
    platform: &impl RepeatPlatform,
    sleep: impl Fn(Duration),
    #[cfg(target_os = "macos")] warn: impl FnOnce(std::fmt::Arguments<'_>),
) -> RepeatReply {
    use tauri::Manager;
    let QueuedRepeat {
        intent,
        session,
        step,
    } = queued;
    let capture = app.state::<DesktopAudioCapture>();
    let owner = TrustedCaptureOwner::from_window_label("overlay");
    // A refusal still retires its own tap. Never cancel jobs by intent here.
    let discard = |generation, may_act: &dyn Fn() -> bool| {
        let cancel = CancelCapture {
            owner: owner.clone(),
            intent_id: intent.clone(),
            session_id: session.clone(),
            reason: "recopy_gesture",
        };
        let runtime = app.state::<EchoRuntime>();
        cancel_marking_recopy(&runtime, &capture, Some(generation), cancel, may_act).is_ok()
    };
    let claim = match step {
        QueuedStep::Claim(claim) => *claim,
        QueuedStep::Stage(staging) => {
            let (is_done, done) = if let Some(session_id) = session.clone() {
                let stage = StopCapture {
                    owner: owner.clone(),
                    intent_id: intent.clone(),
                    session_id,
                };
                let staged = capture.stage(stage, move || staging.waiting.is_open(Instant::now()));
                (staged.is_ok(), Gesture::Staged)
            } else {
                // There is nothing to commit yet, so a tap that stops only cancels the start.
                (staging.discard(discard), Gesture::Discarded)
            };
            return RepeatReply::Gesture(if is_done { done } else { Gesture::Cancelled });
        }
    };
    let confirmed = (claim.discard).confirm(|generation| discard(generation, &|| true));
    let outcome = RepeatPaste::after_cancel(
        claim.grant,
        confirmed,
        app,
        platform,
        sleep,
        #[cfg(target_os = "macos")]
        warn,
    );
    RepeatReply::Outcome(outcome.unwrap_or_else(|refusal| refusal))
}

/// Blocking. `may_act` is asked under the lock of the capture, right before that is taken away. It must
/// not take a lock.
pub(super) fn cancel_marking_recopy(
    runtime: &EchoRuntime,
    capture: &DesktopAudioCapture,
    expected: Option<u64>,
    request: CancelCapture,
    may_act: impl FnOnce() -> bool,
) -> Result<(), CaptureError> {
    let intent_id = request.intent_id.clone();
    let mut marked = false;
    let result = capture.cancel_recopy_of(expected, request, || {
        if !may_act() {
            return false;
        }
        // Only the winner of the gate claim may set or withdraw this mark.
        marked = runtime.mark_recopy_cancel(&intent_id).is_ok();
        true
    });
    if !marked {
        return result.and(Err(unavailable("recopy_cancel")));
    }
    let unspent = runtime
        .clear_recopy_cancel(&intent_id)
        .map_err(|_| unavailable("recopy_cancel"))?;
    result?;
    if unspent {
        return Err(unavailable("recopy_cancel"));
    }
    Ok(())
}

fn trusted_owner(window: &WebviewWindow<impl tauri::Runtime>) -> TrustedCaptureOwner {
    TrustedCaptureOwner::from_window_label(window.label())
}

fn cancel_reason(reason: &str) -> &'static str {
    match reason {
        "hotkey_released" => "hotkey_released",
        "window_closed" => "window_closed",
        "user_cancelled" => "user_cancelled",
        "superseded" => "superseded",
        _ => "unspecified",
    }
}

fn permission_error(permission: &str, is_windows: bool) -> CaptureError {
    let code = if is_windows && permission == "denied" {
        CaptureErrorCode::MicrophonePermissionDenied
    } else {
        CaptureErrorCode::MicrophoneUnavailable
    };
    let stage = if is_windows && permission != "denied" {
        "permission_unconfirmed"
    } else {
        "permission"
    };
    CaptureError::new(code, stage).at_phase(CapturePhase::PermissionPending)
}

/// `not_required` is Linux, which has no per-app microphone consent outside sandboxes.
fn permission_allows_native_capture(permission: &str) -> bool {
    matches!(permission, "authorized" | "not_required")
}

fn unavailable(stage: &'static str) -> CaptureError {
    CaptureError::new(CaptureErrorCode::CoordinatorUnavailable, stage)
}

fn validate_identifier(value: &str, stage: &'static str) -> Result<(), CaptureError> {
    let is_valid = !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if is_valid {
        Ok(())
    } else {
        Err(CaptureError::new(
            CaptureErrorCode::InvalidReservation,
            stage,
        ))
    }
}

fn validate_purpose_owner(
    owner: &TrustedCaptureOwner,
    purpose: CapturePurpose,
) -> Result<(), CaptureError> {
    let is_allowed = matches!(
        (owner.as_str(), purpose),
        ("overlay", CapturePurpose::PushToTalk)
    );
    if is_allowed {
        Ok(())
    } else {
        Err(CaptureError::new(
            CaptureErrorCode::InvalidOwner,
            "purpose_owner",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_binds_after_permission_and_cancels_when_source_evidence_fails() {
        use crate::audio::tests::fixtures::{spawn_coordinator, FakeBackend};
        use crate::services::local_models::LocalModels;
        use crate::storage::{EchoStorage, SettingsPatch, TranscriptionSource};
        use tauri::Manager;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.sqlite3");
        let app = tauri::test::mock_builder()
            .manage(crate::storage::test_support::initialized(&path))
            .manage(std::sync::Arc::new(LocalModels::new(root.path().into())))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap()
        };
        let dashboard = window("dashboard");
        let overlay = window("overlay");
        let storage = app.state::<EchoStorage>();
        let (mut backend, input) = FakeBackend::continuous();
        let selected = "a".repeat(64);
        backend.resolutions.push_back(Ok(Some(selected.clone())));
        let opened = backend.opened.clone();
        let capture = spawn_coordinator(
            backend,
            crate::audio::AudioCapturePolicy {
                minimum_capture_duration: std::time::Duration::ZERO,
                minimum_sample_count: 0,
                ..Default::default()
            },
        );
        let sounds = crate::audio::tests::fixtures::observe_sounds(&capture);
        let request = |id: &str| StartAudioCaptureRequest {
            arm_repeat: false,
            intent_id: id.into(),
            purpose: CapturePurpose::PushToTalk,
        };
        let db = rusqlite::Connection::open(&path).unwrap();
        tauri::async_runtime::block_on(async {
            assert_eq!(
                list_inputs_for(&overlay).await.err().as_deref(),
                Some("window_not_authorized")
            );
            let denied = start_capture_with(
                &request("dashboard"),
                &dashboard,
                &capture,
                app.handle().clone(),
                None,
                async |_, _| panic!("unauthorized permission request"),
            )
            .await
            .unwrap_err();
            assert_eq!(denied.code, CaptureErrorCode::InvalidOwner);
            assert!(!capture.has_reservation());

            let refused = start_capture_with(
                &request("denied"),
                &overlay,
                &capture,
                app.handle().clone(),
                None,
                async |pending, capture| check_permission(pending, capture, "denied"),
            )
            .await
            .unwrap_err();
            assert_eq!(refused.phase, CapturePhase::PermissionPending);
            assert!(!capture.has_reservation());
            assert!(opened.lock().unwrap().is_empty());

            let models = app.state::<std::sync::Arc<LocalModels>>();
            let cancelled = start_capture_with(
                &request("pending"),
                &overlay,
                &capture,
                app.handle().clone(),
                None,
                async |pending, capture| {
                    assert!(models.engine.transition().is_err());
                    let cancel = CancelCapture {
                        owner: trusted_owner(&overlay),
                        intent_id: pending.intent_id.clone(),
                        session_id: None,
                        reason: "recopy_gesture",
                    };
                    capture.cancel_recopy(cancel, || {}).unwrap();
                    // A system prompt may remain open after the actor confirms cancellation.
                    assert!(models.engine.transition().is_ok());
                    Ok(())
                },
            )
            .await
            .unwrap_err();
            assert_eq!(cancelled.code, CaptureErrorCode::CaptureCancelled);
            assert!(!capture.has_reservation());
            assert!(opened.lock().unwrap().is_empty());

            let switching = models.engine.transition().unwrap();
            let blocked = start_capture_with(
                &request("blocked"),
                &overlay,
                &capture,
                app.handle().clone(),
                None,
                async |_, _| panic!("transition must win before microphone permission"),
            )
            .await
            .unwrap_err();
            assert_eq!(blocked.stage, "destination");
            assert!(!capture.has_reservation());
            drop(switching);
            let failed = start_capture_with(
                &request("invalid"),
                &overlay,
                &capture,
                app.handle().clone(),
                None,
                async |_, capture| {
                    assert!(capture.has_reservation());
                    assert!(app
                        .state::<std::sync::Arc<LocalModels>>()
                        .engine
                        .transition()
                        .is_err());
                    db.execute(
                        "INSERT INTO schema_meta VALUES('transcription_source','1')",
                        [],
                    )
                    .unwrap();
                    Ok(())
                },
            )
            .await
            .unwrap_err();
            assert_eq!(failed.stage, "settings");
            assert!(!capture.has_reservation());
            assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
            assert!(storage.read_settings().is_err());
            db.execute(
                "DELETE FROM schema_meta WHERE key='transcription_source'",
                [],
            )
            .unwrap();

            let select = |revision, source| {
                storage
                    .update_settings(
                        revision,
                        SettingsPatch {
                            microphone_input: crate::storage::PatchValue::Value(
                                (source == TranscriptionSource::Hosted).then(|| selected.clone()),
                            ),
                            recording_sounds: Some(source == TranscriptionSource::Hosted),
                            recording_sound_volume: Some(
                                if source == TranscriptionSource::Hosted {
                                    37
                                } else {
                                    0
                                },
                            ),
                            transcription_source: Some(source),
                            ..Default::default()
                        },
                    )
                    .unwrap()
            };
            select(0, TranscriptionSource::Local);
            let session = start_capture_with(
                &request("next"),
                &overlay,
                &capture,
                app.handle().clone(),
                None,
                async |_, capture| {
                    assert!(capture.has_reservation());
                    select(1, TranscriptionSource::Hosted);
                    Ok(())
                },
            )
            .await
            .unwrap();
            select(2, TranscriptionSource::Local);
            assert_eq!(*opened.lock().unwrap(), [Some(selected.clone())]);
            assert!(!session.microphone_fallback);
            input.feed(&capture, 0.25, 500);
            let owner = trusted_owner(&overlay);
            let meta = capture
                .stop(StopCapture {
                    owner: owner.clone(),
                    intent_id: session.intent_id,
                    session_id: session.session_id,
                })
                .unwrap();
            let lease = capture
                .lease_artifact(owner.clone(), meta.artifact_id.clone())
                .unwrap();
            assert!(lease.route.unwrap().local.is_none());
            assert_eq!(
                sounds
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .unwrap(),
                (false, 37)
            );
            capture
                .release_artifact(crate::audio::ArtifactReleaseRequest {
                    owner,
                    artifact_id: meta.artifact_id,
                    lease_id: lease.lease_id,
                    disposition: crate::audio::ArtifactReleaseDisposition::Discard,
                })
                .unwrap();
            assert!(!capture.has_reservation());
        });
    }

    // Keep: with a removed Hosted model Echo must refuse before it asks for the microphone, and
    // never fall back to another destination. The same row on Local still records.
    #[test]
    fn a_removed_hosted_model_refuses_before_permission_and_local_still_records() {
        use crate::audio::tests::fixtures::{spawn_coordinator, FakeBackend};
        use crate::services::credentials::{tests::CountingStore, CredentialService};
        use crate::services::local_models::LocalModels;
        use crate::storage::EchoStorage;
        use std::sync::{Arc, Mutex};
        use tauri::{Listener, Manager};

        for id in crate::providers::retired::ACCOUNTS {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("settings.sqlite3");
            let store = CountingStore::default();
            let runtime = EchoRuntime::default();
            let app = tauri::test::mock_builder()
                .manage(crate::storage::test_support::initialized(&path))
                .manage(Arc::new(LocalModels::new(root.path().into())))
                .manage(CredentialService::new(store.clone()))
                .manage(runtime.clone())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let states = Arc::new(Mutex::new(Vec::new()));
            let seen = states.clone();
            app.listen("echo-desktop-state", move |event| {
                let state: serde_json::Value = serde_json::from_str(event.payload()).unwrap();
                seen.lock()
                    .unwrap()
                    .push(state["snapshot"]["lastError"].clone());
            });
            let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
                .build()
                .unwrap();
            let (backend, _input) = FakeBackend::continuous();
            let opened = backend.opened.clone();
            let capture = spawn_coordinator(backend, Default::default());
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute(
                "UPDATE settings SET value_json=json_set(value_json,'$.providerId',?1)",
                [id],
            )
            .unwrap();
            let start = |intent: &str, asked: &std::cell::Cell<usize>| {
                tauri::async_runtime::block_on(start_capture_with(
                    &StartAudioCaptureRequest {
                        arm_repeat: false,
                        intent_id: intent.into(),
                        purpose: CapturePurpose::PushToTalk,
                    },
                    &overlay,
                    &capture,
                    app.handle().clone(),
                    None,
                    async |_, _| {
                        asked.set(asked.get() + 1);
                        Ok(())
                    },
                ))
            };
            let asked = std::cell::Cell::new(0);

            // The committed row decides if the runtime has not read it yet, and a row nobody can
            // read allows no recording.
            db.execute_batch("ALTER TABLE settings RENAME TO unreadable")
                .unwrap();
            let unreadable = start("unreadable", &asked).unwrap_err();
            assert_eq!(unreadable.code, CaptureErrorCode::CoordinatorUnavailable);
            assert_eq!(asked.get(), 0);
            db.execute_batch("ALTER TABLE unreadable RENAME TO settings")
                .unwrap();
            let late = start("late", &asked).unwrap_err();
            assert_eq!(late.code, CaptureErrorCode::HostedModelRequired);
            assert!(!late.retryable);
            assert_eq!(asked.get(), 0);
            assert_eq!(*states.lock().unwrap(), ["hosted_model_required"]);
            states.lock().unwrap().clear();

            let storage = app.state::<EchoStorage>();
            let settings = storage.read_settings().unwrap().settings;
            runtime.replace_persisted_settings(1, &settings).unwrap();
            let refused = start("refused", &asked).unwrap_err();
            assert_eq!(
                serde_json::to_value(refused.code).unwrap(),
                "hosted_model_required"
            );
            assert_eq!(asked.get(), 0);
            assert_eq!(*states.lock().unwrap(), ["hosted_model_required"]);
            assert!(!capture.has_reservation());
            assert_eq!(capture.snapshot().unwrap().artifact_count, 0);
            assert!(opened.lock().unwrap().is_empty());
            // The refusal gives the destination back, so the user can choose a model.
            let models = app.state::<Arc<LocalModels>>();
            drop(models.engine.transition().unwrap());

            db.execute_batch(
                "UPDATE settings SET value_json=json_set(value_json,'$.transcriptionSource','local');
                 INSERT INTO schema_meta VALUES('transcription_source','1');",
            )
            .unwrap();
            let settings = storage.read_settings().unwrap().settings;
            assert_eq!(settings.provider_id, id);
            runtime.replace_persisted_settings(2, &settings).unwrap();
            let session = start("local", &asked).unwrap();
            assert_eq!(asked.get(), 1);
            assert_eq!(opened.lock().unwrap().len(), 1);
            capture
                .cancel(CancelCapture {
                    owner: trusted_owner(&overlay),
                    intent_id: session.intent_id,
                    session_id: Some(session.session_id),
                    reason: "user_cancelled",
                })
                .unwrap();
            assert!(store.calls().is_empty());
        }
    }

    #[test]
    fn only_overlay_may_start_dictation_capture() {
        for label in ["overlay", "dashboard", "unknown"] {
            let result = validate_purpose_owner(
                &TrustedCaptureOwner::from_window_label(label),
                CapturePurpose::PushToTalk,
            );
            if label == "overlay" {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.unwrap_err().code, CaptureErrorCode::InvalidOwner);
            }
        }
    }

    #[test]
    fn repeat_ipc_accepts_only_intent_and_optional_session() {
        for field in [
            "owner",
            "text",
            "target",
            "restoreClipboard",
            "armRepeat",
            "generation",
        ] {
            let value = serde_json::json!({"intentId":"tap",field:"forged"});
            assert!(serde_json::from_value::<RepeatRequest>(value).is_err());
        }
        let start: StartAudioCaptureRequest =
            serde_json::from_value(serde_json::json!({"intentId":"tap","purpose":"push_to_talk"}))
                .unwrap();
        assert!(!start.arm_repeat);
        assert!(
            serde_json::from_value::<RepeatRequest>(serde_json::json!({"intentId":"tap"})).is_ok()
        );
    }

    // Keep: the renderer names a recording, a gesture and one of three steps, and nothing else. The
    // call without a step stays the one of the press that starts a recording.
    #[test]
    fn a_fresh_gesture_names_only_itself_and_its_step() {
        let read = |value| serde_json::from_value::<RepeatCall>(value);
        for action in ["arm", "stage", "claim"] {
            let full = serde_json::json!({
                "action": action, "intentId": "tap", "sessionId": "session", "gestureId": "g1",
            });
            assert!(matches!(read(full.clone()), Ok(RepeatCall::Gesture(_))));
            let mut starting = full.clone();
            starting.as_object_mut().unwrap().remove("sessionId");
            assert!(matches!(read(starting), Ok(RepeatCall::Gesture(_))));
            for field in ["text", "target", "owner", "generation", "gesture_id"] {
                let mut forged = full.clone();
                forged[field] = "forged".into();
                assert!(read(forged).is_err(), "{action} {field}");
            }
            for field in ["action", "intentId", "gestureId"] {
                let mut partial = full.clone();
                partial.as_object_mut().unwrap().remove(field);
                assert!(read(partial).is_err(), "{action} without {field}");
            }
        }
        let unknown = serde_json::json!({"action":"commit","intentId":"tap","gestureId":"g1"});
        assert!(read(unknown).is_err());
        let first = serde_json::json!({"intentId": "tap", "sessionId": "session"});
        assert!(matches!(read(first), Ok(RepeatCall::First(_))));
    }

    #[test]
    fn retired_and_unknown_capture_purposes_are_rejected() {
        let dictation = serde_json::json!({"purpose": "push_to_talk", "intentId": "intent-a"});
        assert!(serde_json::from_value::<StartAudioCaptureRequest>(dictation).is_ok());
        for purpose in ["compare", "unknown"] {
            let request = serde_json::json!({"purpose": purpose, "intentId": "intent-a"});
            assert!(serde_json::from_value::<StartAudioCaptureRequest>(request).is_err());
        }
    }

    #[test]
    fn only_the_overlays_recopy_cancel_settles_without_an_error() {
        use crate::audio::tests::fixtures::{begin, observe_capture, owner, FakeBackend};
        for (label, reason, correct_session) in [
            ("overlay", "recopy_gesture", true),
            ("overlay", "recopy_gesture", false),
            ("dashboard", "recopy_gesture", true),
            ("overlay", "user_cancelled", true),
            ("overlay", "dictation_cancelled", true),
        ] {
            let runtime = EchoRuntime::default();
            let observer = runtime.clone();
            let (backend, _) = FakeBackend::continuous();
            let capture = observe_capture(
                backend,
                Default::default(),
                std::sync::Arc::new(move |event| {
                    observer.apply_capture_event(&event).unwrap();
                }),
            );
            let session = begin(&capture, owner("overlay"), "intent-a");
            let request = CancelCapture {
                owner: owner(label),
                intent_id: session.intent_id.clone(),
                session_id: Some(if correct_session {
                    session.session_id.clone()
                } else {
                    "wrong".into()
                }),
                reason,
            };
            let result = cancel_marking_recopy(&runtime, &capture, None, request, || true);
            let confirmed = label == "overlay" && reason == "recopy_gesture" && correct_session;
            assert_eq!(result.is_ok(), confirmed);
            if !confirmed {
                assert!(capture.has_reservation());
                capture
                    .cancel(CancelCapture {
                        owner: owner("overlay"),
                        intent_id: session.intent_id,
                        session_id: Some(session.session_id),
                        reason: "user_cancelled",
                    })
                    .unwrap();
                capture.snapshot().unwrap();
            }
            let snapshot = runtime.desktop_snapshot().unwrap().snapshot;
            assert_eq!(snapshot.last_error.is_none(), confirmed);
        }
    }

    // Keep: capture cannot start from unknown consent or the retired unsupported status.
    #[test]
    fn microphone_capture_requires_confirmed_permission() {
        assert!(permission_allows_native_capture("authorized"));
        // Linux has no microphone consent model, so nothing is left to confirm.
        assert!(permission_allows_native_capture("not_required"));
        assert!(!permission_allows_native_capture("unsupported"));
        assert!(!permission_allows_native_capture("unknown"));
        assert!(!permission_allows_native_capture("denied"));
        assert!(!permission_allows_native_capture("restricted"));
        assert!(!permission_allows_native_capture("not_determined"));
    }

    // Keep: unreadable consent is distinct from an explicit Windows denial.
    #[test]
    fn microphone_unconfirmed_access_is_not_reported_as_denied() {
        let error = permission_error("unknown", true);
        assert_eq!(error.code, CaptureErrorCode::MicrophoneUnavailable);
        assert_eq!(error.stage, "permission_unconfirmed");
        assert_eq!(error.phase, CapturePhase::PermissionPending);
        assert_eq!(
            permission_error("denied", true).code,
            CaptureErrorCode::MicrophonePermissionDenied
        );
        assert_eq!(
            permission_error("denied", false).code,
            CaptureErrorCode::MicrophoneUnavailable
        );
    }
}
