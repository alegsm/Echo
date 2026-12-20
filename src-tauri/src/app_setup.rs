use crate::audio::{AudioCapturePolicy, DesktopAudioCapture, TrustedCaptureOwner};
use crate::commands::stt::segments::CaptureDictations;
use crate::services::apple_speech::AppleSpeech;
use crate::services::background_mode::{self, CloseAction};
use crate::services::local_models::LocalModels;
use crate::services::login_item;
use crate::services::polish::Polish;
use crate::services::runtime::EchoRuntime;
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::services::updater;
use crate::{commands, diagnostics, platform};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, WindowEvent};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FnHotkeyEvent {
    state: &'static str,
}

pub fn setup_application(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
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
    if let Err(error) = diagnostics::harden_log_directory_permissions(app.handle()) {
        log::warn!("Could not harden diagnostic log permissions: {error}");
    }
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
    app.manage(CaptureDictations::with_partial_publisher(
        commands::stt::events::overlay_partial_publisher(app.handle().clone()),
    ));
    let event_handle = app.handle().clone();
    let runtime = app.state::<EchoRuntime>().inner().clone();
    let audio_capture = DesktopAudioCapture::start(
        AudioCapturePolicy::default(),
        std::sync::Arc::new(move |event| {
            commands::stt::segments::capture_event(&event_handle, &event);
            publish_capture_state(&event_handle, &runtime, &event);
            let _ = event_handle.emit("echo-audio-capture", event);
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
            let _ = dashboard.emit_to("dashboard", "echo-polish-credentials", event);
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
            platform::set_fn_hotkey_capture_enabled(false);
            if let Err(error) = app_handle.global_shortcut().unregister_all() {
                log::warn!("Could not unregister overlay shortcuts: {error}");
            }
            let _ = jobs.cancel_owner("overlay");
            app_handle.state::<CaptureDictations>().cancel_all();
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
