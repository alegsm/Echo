use crate::audio::{
    level_clock_ms, AudioCapturePolicy, AudioLevel, CaptureEvent, CaptureEventSink, CapturePhase,
    DesktopAudioCapture, LevelSink, TrustedCaptureOwner, LEVEL_INTERVAL, LEVEL_LIFETIME,
};
use crate::commands::stt::segments::CaptureDictations;
use crate::services::apple_speech::AppleSpeech;
use crate::services::background_mode::{self, CloseAction};
use crate::services::local_models::LocalModels;
use crate::services::login_item;
use crate::services::polish::Polish;
use crate::services::runtime::EchoRuntime;
use crate::services::updater;
use crate::services::{repeat_paste::RepeatPaste, transcription_jobs::TranscriptionJobs};
use crate::{commands, platform};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, WindowEvent};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FnHotkeyEvent {
    state: &'static str,
}

pub fn setup_application(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    app.state::<crate::bounded_log::Control>().start();
    let audio_capture = initialize_runtime(app)?;
    updater::manage(app.handle());
    let launched_at_login =
        std::env::args().any(|argument| argument == background_mode::LAUNCHED_AT_LOGIN_ARG);
    let dashboard_visible =
        background_mode::dashboard_visible_at_start(launched_at_login, &app.state::<EchoRuntime>());
    create_startup_windows(app, dashboard_visible)?;
    configure_overlay(app, &audio_capture);
    #[cfg(target_os = "windows")]
    if let Some(overlay) = app.get_webview_window("overlay") {
        use_executable_icons(&overlay);
    }
    if let Some(dashboard) = app.get_webview_window(background_mode::DASHBOARD_LABEL) {
        configure_dashboard(app.handle(), &dashboard);
    }
    start_modifier_monitor(app);
    show_tray_and_dashboard(app, dashboard_visible);
    updater::start(app.handle());
    Ok(())
}

// tauri.conf.json marks both windows `create: false`, so no renderer exists until the
// state its commands read is managed. A command that reads unmanaged state panics, and
// on Windows WebView2 delivers a loaded window's calls while the next window is still
// being built, inside a callback a panic cannot unwind through: Echo aborts.
// On a hidden login launch, only the overlay is created at startup; the dashboard is
// built on first open.
fn create_startup_windows<R: tauri::Runtime>(
    app: &tauri::App<R>,
    create_dashboard: bool,
) -> tauri::Result<()> {
    for window in app.config().app.windows.iter().filter(|w| !w.create) {
        if !create_dashboard && window.label == background_mode::DASHBOARD_LABEL {
            continue;
        }
        tauri::WebviewWindowBuilder::from_config(app.handle(), window)?.build()?;
    }
    if !create_dashboard {
        background_mode::defer_dashboard(app.handle());
    }
    Ok(())
}

pub(crate) fn build_and_configure_dashboard<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> tauri::Result<tauri::WebviewWindow<R>> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == background_mode::DASHBOARD_LABEL)
        .cloned()
        .ok_or(tauri::Error::WindowNotFound)?;
    let dashboard = tauri::WebviewWindowBuilder::from_config(app, &config)?.build()?;
    configure_dashboard(app, &dashboard);
    Ok(dashboard)
}

// tauri.conf.json keeps the dashboard hidden when it is built, so a login launch never
// flashes it.
// The tray is applied first because a hidden start leaves the Dock only with a tray.
fn show_tray_and_dashboard(app: &tauri::App, dashboard_visible: bool) {
    let runtime = app.state::<EchoRuntime>();
    background_mode::apply_run_in_background(
        app.handle(),
        runtime.run_in_background().unwrap_or(false),
    );
    if dashboard_visible {
        background_mode::show_dashboard(app.handle());
    } else {
        background_mode::apply_dock_visibility(
            app.handle(),
            background_mode::dock_icon_visible(false, background_mode::tray_present(app.handle())),
        );
    }
    login_item::refresh_at_startup(app.handle(), runtime.launch_at_login().unwrap_or(false));
}

pub fn shutdown_application<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(repeat) = app.try_state::<RepeatPaste>() {
        repeat.revoke(None);
    }
    if let Some(storage) = app.try_state::<crate::storage::EchoStorage>() {
        storage.close_usage();
    }
    if let Some(levels) = app.try_state::<Arc<LevelDispatch>>() {
        levels.clear();
    }
    if let Some(service) = app.try_state::<crate::services::credentials::CredentialService>() {
        service.polish.close();
    }
    let models = app.try_state::<std::sync::Arc<LocalModels>>();
    if let Some(models) = &models {
        models.engine.close_admission();
    }
    let polish = app.try_state::<Polish>();
    if let Some(polish) = &polish {
        polish.close();
    }
    if let Some(dictations) = app.try_state::<CaptureDictations>() {
        dictations.cancel_all();
    }
    if let Some(monitor) = app.try_state::<platform::NativeModifierMonitor>() {
        monitor.shutdown();
    }
    if let Some(jobs) = app.try_state::<TranscriptionJobs>() {
        for owner in ["overlay", "dashboard"] {
            let _ = jobs.cancel_owner(owner);
        }
    }
    if let Some(polish) = polish {
        polish.wait();
    }
    if let Some(speech) = app.try_state::<AppleSpeech>() {
        speech.shutdown();
    }
    if let Some(models) = models {
        models.shutdown();
    }
    if let Some(capture) = app.try_state::<DesktopAudioCapture>() {
        capture.shutdown();
    }
    if let Some(control) = app.try_state::<crate::bounded_log::Control>() {
        control.stop();
    }
}

fn initialize_polish<R: tauri::Runtime>(
    app: &impl Manager<R>,
    directory: std::path::PathBuf,
    models: &LocalModels,
) {
    let dashboard = app.app_handle().clone();
    let polish = Polish::new(directory, models.engine.clone(), move |event| {
        let _ = dashboard.emit_to("dashboard", "echo-polish-status", event);
    });
    // The overlay may still hold a notice about the activation that ends. It learns only the number.
    let (overlay, mut ended) = (app.app_handle().clone(), polish.ended());
    tauri::async_runtime::spawn(async move {
        while ended.changed().await.is_ok() {
            let activation = *ended.borrow_and_update();
            let _ = overlay.emit_to("overlay", "echo-correction-ended", activation);
        }
    });
    app.state::<crate::services::credentials::CredentialService>()
        .polish
        .bind(&polish);
    app.manage(polish);
}

fn initialize_runtime(
    app: &mut tauri::App,
) -> Result<DesktopAudioCapture, Box<dyn std::error::Error>> {
    let directory = commands::storage::setup::directory(app)?;
    let persisted = bootstrap(app, &directory)?;
    let models = std::sync::Arc::new(LocalModels::new(directory.clone()));
    initialize_polish(app, directory, &models);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let handle = app.handle().clone();
        models.engine.observe(move |status| {
            let _ = handle.emit_to("dashboard", "echo-local-engine-status", status);
        });
    }
    app.manage(AppleSpeech::default());
    app.manage(models.clone());
    if let Some(model_id) = persisted.settings.selected_parakeet() {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = models.reserve(model_id).verify(|| true);
            if let Ok(status) = models.request(
                model_id,
                crate::services::local_models::Action::Read,
                std::sync::Arc::new(|_| {}),
            ) {
                let _ = handle.emit_to("dashboard", "echo-local-model-status", status);
            }
        });
    }
    app.manage(RepeatPaste::default());
    let levels = Arc::new(LevelDispatch::default());
    app.manage(levels.clone());
    let partial = commands::stt::events::overlay_partial_publisher(app.handle().clone());
    let live = commands::stt::events::overlay_live_publisher(app.handle().clone());
    app.manage(CaptureDictations::with_partial_publisher(partial).with_live_previews(live));
    let level_handle = app.handle().clone();
    let event_handle = app.handle().clone();
    let runtime = app.state::<EchoRuntime>().inner().clone();
    let audio_capture = DesktopAudioCapture::start(
        AudioCapturePolicy::default(),
        levels.capture_sink(move |event| {
            commands::stt::segments::capture_event(&event_handle, &event);
            publish_capture_state(&event_handle, &runtime, &event);
            let _ = event_handle.emit("echo-audio-capture", event);
        }),
        levels.level_sink(move |queue| {
            let app = level_handle.clone();
            tauri::async_runtime::spawn_blocking(move || {
                queue.dispatch(&app, || (Instant::now(), level_clock_ms()))
            });
        }),
    )
    .map_err(|error| std::io::Error::other(error.to_string()))?;
    audio_capture
        .apply_diagnostics_setting(persisted.revision, persisted.settings.debug_logging_enabled)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    app.manage(audio_capture.clone());
    #[cfg(target_os = "macos")]
    {
        crate::services::performance::apply_setting(
            app.handle(),
            persisted.revision,
            persisted.settings.debug_logging_enabled,
        );
        crate::services::overlay_recycle::start(app.handle());
    }
    Ok(audio_capture)
}

fn publish_capture_state<R: tauri::Runtime>(
    app: &AppHandle<R>,
    runtime: &EchoRuntime,
    event: &crate::audio::CaptureEvent,
) {
    if event.outcome == "recording_progress" {
        return;
    }
    if let Ok(envelope) = runtime.apply_capture_event(event) {
        let _ = app.emit("echo-desktop-state", envelope);
    }
}

fn bootstrap<R: tauri::Runtime>(
    app: &impl Manager<R>,
    directory: &std::path::Path,
) -> std::io::Result<crate::storage::SettingsEnvelope> {
    // Tauri keeps the first managed value, so an injected test service stays in place.
    app.manage(crate::services::credentials::CredentialService::default());
    let dashboard = app.app_handle().clone();
    app.state::<crate::services::credentials::CredentialService>()
        .polish
        .observe(move |event| {
            let event = commands::provider_credentials::describe(&dashboard, event);
            let _ = dashboard.emit_to("dashboard", "echo-provider-credentials", event);
        });
    let persisted = commands::storage::setup::initialize(app, directory)?;
    app.state::<EchoRuntime>()
        .replace_persisted_settings(persisted.revision, &persisted.settings)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(persisted)
}

#[cfg(test)]
#[path = "app_setup_tests.rs"]
mod tests;

fn configure_overlay(app: &tauri::App, audio_capture: &DesktopAudioCapture) {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return;
    };
    let (width, height) = (80.0, 80.0);
    let _ = overlay.set_size(LogicalSize::new(width, height));
    if let Err(error) =
        commands::overlay_position::place_at_bottom_center(&overlay, width, height, 0.0, Some(80.0))
    {
        log::warn!("Could not place overlay at startup: {error}");
    }
    commands::overlay_position::keep_on_top(&overlay);
    let app_handle = app.handle().clone();
    let capture = audio_capture.clone();
    let jobs = app.state::<TranscriptionJobs>().inner().clone();
    overlay.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
        ) {
            app_handle.state::<RepeatPaste>().revoke(None);
            app_handle.state::<Arc<LevelDispatch>>().clear();
            platform::set_fn_hotkey_capture_enabled(false);
            if let Err(error) = app_handle.global_shortcut().unregister_all() {
                log::warn!("Could not unregister overlay shortcuts: {error}");
            }
            let _ = jobs.cancel_owner("overlay");
            for job in app_handle.state::<CaptureDictations>().cancel_all() {
                let _ = app_handle
                    .state::<EchoRuntime>()
                    .job_cancelled(job.job_sequence);
            }
            let _ = capture.cleanup_owner(TrustedCaptureOwner::from_window_label("overlay"));
        }
    });
}

fn configure_dashboard<R: tauri::Runtime>(app: &AppHandle<R>, dashboard: &tauri::WebviewWindow<R>) {
    let app_handle = app.clone();
    let runtime = app.state::<EchoRuntime>().inner().clone();
    let window = dashboard.clone();
    dashboard.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            if let Some(speech) = app_handle.try_state::<AppleSpeech>() {
                speech.owner_gone();
            }
        }
        let WindowEvent::CloseRequested { api, .. } = event else {
            return;
        };
        // Hiding skips owner cleanup: the dashboard holds no capture or job grant, and
        // the overlay keeps dictation running.
        if background_mode::close_action(&runtime) == CloseAction::Hide {
            api.prevent_close();
            if let Err(error) = window.hide() {
                log::warn!("Could not hide the dashboard: {error}");
            }
            background_mode::apply_dock_visibility(
                &app_handle,
                background_mode::dock_icon_visible(
                    false,
                    background_mode::tray_present(&app_handle),
                ),
            );
            return;
        }
        if let Some(speech) = app_handle.try_state::<AppleSpeech>() {
            speech.owner_gone();
        }
        if let Some(capture) = app_handle.try_state::<DesktopAudioCapture>() {
            let _ = capture.cleanup_owner(TrustedCaptureOwner::from_window_label("dashboard"));
        }
        if let Some(jobs) = app_handle.try_state::<TranscriptionJobs>() {
            let _ = jobs.cancel_owner("dashboard");
        }
        app_handle.exit(0);
    });
    #[cfg(target_os = "windows")]
    {
        let _ = dashboard.set_decorations(false);
        use_executable_icons(dashboard);
    }
}

// Tauri sets only a stretched small icon. The overlay skips the taskbar but still
// appears in Alt-Tab, so both windows use the executable's sized icon frames.
#[cfg(target_os = "windows")]
fn use_executable_icons<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    let Ok(handle) = window.hwnd() else {
        log::warn!("Window handle unavailable; keeping the default window icons");
        return;
    };
    let mut icons = platform::WindowIcons::new(handle.0);
    icons.apply();
    let icons = std::sync::Mutex::new(icons);
    window.on_window_event(move |event| {
        let is_rescaled = matches!(event, WindowEvent::ScaleFactorChanged { .. });
        if !is_rescaled && !matches!(event, WindowEvent::Destroyed) {
            return;
        }
        let mut icons = icons
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_rescaled {
            icons.apply();
        } else {
            icons.release();
        }
    });
}

fn start_modifier_monitor(app: &tauri::App) {
    let handle = app.handle().clone();
    let health_handle = handle.clone();
    let result = platform::start_modifier_monitor(
        move |pressed| {
            #[cfg(target_os = "macos")]
            if pressed {
                crate::services::performance::mark_key();
            }
            let _ = handle.emit(
                "echo-fn-hotkey",
                FnHotkeyEvent {
                    state: if pressed { "pressed" } else { "released" },
                },
            );
        },
        move |available| {
            publish_modifier_availability(&health_handle, available);
            let _ = health_handle.emit(
                "echo-fn-hotkey",
                FnHotkeyEvent {
                    state: if available {
                        "available"
                    } else {
                        "unavailable"
                    },
                },
            );
        },
    );
    match result {
        Ok(modifier_monitor) => {
            app.manage(modifier_monitor);
        }
        Err(error) => {
            log::warn!("Native modifier monitor unavailable: {error}");
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            publish_modifier_availability(app.handle(), false);
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            let _ = app.emit(
                "echo-fn-hotkey",
                FnHotkeyEvent {
                    state: "unavailable",
                },
            );
        }
    }
}

fn publish_modifier_availability(app: &AppHandle, available: bool) {
    if let Ok(envelope) = app
        .state::<EchoRuntime>()
        .set_native_modifier_available(available)
    {
        let _ = app.emit("echo-desktop-state", envelope);
    }
}

#[derive(Default)]
struct LevelDispatch(Mutex<LevelSlot>);

#[derive(Default)]
struct LevelSlot {
    session: Option<(String, String)>,
    pending: Option<AudioLevel>,
    busy: bool,
    last: Option<Instant>,
}

struct LevelJob(Arc<LevelDispatch>);
type LevelCallback = Box<dyn Fn(String) + Send + Sync>;

impl LevelSlot {
    fn matches(&self, intent: &str, session: &str) -> bool {
        self.session
            .as_ref()
            .is_some_and(|(i, s)| i == intent && s == session)
    }
}

impl LevelDispatch {
    fn capture_sink(
        self: &Arc<Self>,
        publish: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> CaptureEventSink {
        let levels = self.clone();
        Arc::new(move |event| {
            if let (Some(intent), Some(session)) = (&event.intent_id, &event.session_id) {
                if event.outcome == "first_callback" {
                    levels.begin(intent, session);
                } else if matches!(event.phase, CapturePhase::Stopping | CapturePhase::Idle) {
                    levels.retire(intent, session);
                }
            }
            publish(event);
        })
    }

    fn level_sink(
        self: &Arc<Self>,
        schedule: impl Fn(LevelJob) + Send + Sync + 'static,
    ) -> LevelSink {
        let levels = self.clone();
        Arc::new(move |level| {
            let Ok(mut slot) = levels.0.try_lock() else {
                return true;
            };
            if !slot.matches(&level.intent_id, &level.session_id) {
                return false;
            }
            slot.pending = Some(level);
            if !slot.busy {
                slot.busy = true;
                drop(slot);
                schedule(LevelJob(levels.clone()));
            }
            true
        })
    }

    // Never hold the slot lock over scheduling, gate checks, Tauri or JS.
    fn begin(&self, intent: &str, session: &str) {
        if let Ok(mut slot) = self.0.lock() {
            slot.session = Some((intent.to_owned(), session.to_owned()));
            slot.pending = None;
        }
    }

    fn retire(&self, intent: &str, session: &str) {
        if let Ok(mut slot) = self.0.lock() {
            if slot.matches(intent, session) {
                slot.session = None;
                slot.pending = None;
            }
        }
    }

    fn clear(&self) {
        if let Ok(mut slot) = self.0.lock() {
            slot.session = None;
            slot.pending = None;
        }
    }

    fn take(&self, now: Instant, wall_ms: u64) -> Option<AudioLevel> {
        let mut slot = self.0.lock().ok()?;
        let level = slot.pending.take()?;
        if slot
            .last
            .is_some_and(|last| now.duration_since(last) < LEVEL_INTERVAL)
            || wall_ms.checked_sub(level.measured_at_ms)? > LEVEL_LIFETIME.as_millis() as u64
        {
            return None;
        }
        slot.last = Some(now);
        Some(level)
    }
}

impl LevelJob {
    fn dispatch<R: tauri::Runtime>(
        self,
        app: &AppHandle<R>,
        clock: impl FnOnce() -> (Instant, u64),
    ) {
        if let (Some(window), Some(capture)) = (
            app.get_webview_window("overlay"),
            app.try_state::<DesktopAudioCapture>(),
        ) {
            self.deliver(
                &capture,
                clock(),
                |level| window.emit_to("overlay", "echo-audio-level", level),
                |done| window.eval_with_callback("0", done),
            );
        }
    }

    fn deliver(
        self,
        capture: &DesktopAudioCapture,
        (now, wall_ms): (Instant, u64),
        emit: impl FnOnce(AudioLevel) -> tauri::Result<()>,
        evaluate: impl FnOnce(LevelCallback) -> tauri::Result<()>,
    ) {
        let queue = &self.0;
        let Some(level) = queue.take(now, wall_ms) else {
            return;
        };
        if !capture.recording_level_current(&level)
            || !queue
                .0
                .lock()
                .is_ok_and(|slot| slot.matches(&level.intent_id, &level.session_id))
            || emit(level).is_err()
        {
            return;
        }

        // emit_to only enqueues. Keep this job until the next evaluation runs or
        // its callback is discarded. A late callback after an error is inert.
        let job = Arc::new(Mutex::new(Some(self)));
        let finish = move || {
            if let Ok(mut job) = job.lock() {
                job.take();
            }
        };
        let done = finish.clone();
        if evaluate(Box::new(move |_| done())).is_err() {
            finish();
        }
    }
}

impl Drop for LevelJob {
    fn drop(&mut self) {
        let queue = &self.0;
        if let Ok(mut slot) = queue.0.lock() {
            // A new drain must drive the next dispatch. Never replay a stalled frame.
            slot.pending = None;
            slot.busy = false;
        }
    }
}
