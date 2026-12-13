#[tauri::command]
pub fn set_fn_hotkey_capture_enabled(
    window: tauri::WebviewWindow,
    enabled: bool,
) -> Result<bool, String> {
    super::window_authorization::require_overlay(&window)?;
    let available = crate::platform::native_modifier_available();
    crate::platform::set_fn_hotkey_capture_enabled(enabled);
    Ok(available)
}

/// Only the overlay registers shortcuts. The value changes only the Keybinds status text.
#[tauri::command]
pub fn set_fallback_shortcut_registered(
    window: tauri::WebviewWindow,
    registered: bool,
) -> Result<(), String> {
    use tauri::{Emitter, Manager};
    super::window_authorization::require_overlay(&window)?;
    let envelope = window
        .state::<crate::services::runtime::EchoRuntime>()
        .set_fallback_shortcut_registered(registered)
        .map_err(|error| error.to_string())?;
    let _ = window.app_handle().emit("echo-desktop-state", envelope);
    Ok(())
}
