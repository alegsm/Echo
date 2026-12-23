//! Background mode: whether a dashboard close hides or quits, whether the dashboard
//! shows at launch, whether Echo shows in the macOS Dock, and the tray icon that brings
//! the dashboard back while it is hidden and offers the release services/updater.rs
//! found: Update Echo on builds that install, Download Echo Update on builds that only
//! open the download page.

use std::sync::{Mutex, MutexGuard};

use tauri::image::Image;
use tauri::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Runtime, WebviewWindow};

use crate::app_setup;
use crate::services::runtime::EchoRuntime;
use crate::services::updater::{self, TrayOffer, UpdateStatus};

/// Marks a launch started by the OS at login. Login registration must pass this exact
/// argument; it can only keep the dashboard hidden.
pub const LAUNCHED_AT_LOGIN_ARG: &str = "--launched-at-login";
const TRAY_ID: &str = "echo-background";
const OPEN_MENU_ID: &str = "tray-open";
const UPDATE_MENU_ID: &str = "tray-update";
const QUIT_MENU_ID: &str = "tray-quit";
pub(crate) const DASHBOARD_LABEL: &str = "dashboard";
#[cfg(target_os = "windows")]
const OVERLAY_LABEL: &str = "overlay";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum DeferredDashboardPhase {
    #[default]
    NotDeferred,
    Deferred,
    Building,
}

/// Tracks whether a hidden login launch deferred creating the dashboard window.
/// Defaults to `NotDeferred` so normal starts and pre-setup single-instance callbacks
/// never start a lazy build.
#[derive(Default)]
pub struct DeferredDashboard {
    phase: Mutex<DeferredDashboardPhase>,
}

impl DeferredDashboard {
    fn lock(&self) -> MutexGuard<'_, DeferredDashboardPhase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(crate) fn defer_dashboard<R: Runtime>(app: &AppHandle<R>) {
    *app.state::<DeferredDashboard>().lock() = DeferredDashboardPhase::Deferred;
}

pub(crate) fn is_dashboard_building<R: Runtime>(app: &AppHandle<R>) -> bool {
    *app.state::<DeferredDashboard>().lock() == DeferredDashboardPhase::Building
}

/// Unwind guard owned by the one lazy dashboard build worker. Any exit that does not
/// disarm it via `complete` — an error or a panic — destroys a dashboard window this
/// build registered and resets the phase to `Deferred` so a later open retries.
pub(crate) struct DashboardBuildGuard<R: Runtime> {
    app: AppHandle<R>,
    active: bool,
}

impl<R: Runtime> DashboardBuildGuard<R> {
    pub(crate) fn try_begin(app: &AppHandle<R>) -> Option<Self> {
        let deferred = app.state::<DeferredDashboard>();
        let mut phase = deferred.lock();
        if *phase != DeferredDashboardPhase::Deferred {
            return None;
        }
        *phase = DeferredDashboardPhase::Building;
        Some(Self {
            app: app.clone(),
            active: true,
        })
    }

    pub(crate) fn complete(mut self) {
        *self.app.state::<DeferredDashboard>().lock() = DeferredDashboardPhase::NotDeferred;
        self.active = false;
    }
}

impl<R: Runtime> Drop for DashboardBuildGuard<R> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if is_dashboard_building(&self.app) {
            if let Some(window) = self.app.get_webview_window(DASHBOARD_LABEL) {
                if let Err(destroy_error) = window.destroy() {
                    log::warn!("Could not clean up failed dashboard window: {destroy_error}");
                }
            }
            *self.app.state::<DeferredDashboard>().lock() = DeferredDashboardPhase::Deferred;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloseAction {
    Hide,
    Exit,
}

/// Reads the committed setting at close time. Echo quits unless the setting is known
/// to be on, so an unavailable runtime never leaves an invisible process behind.
pub fn close_action(runtime: &EchoRuntime) -> CloseAction {
    match runtime.run_in_background() {
        Ok(true) => CloseAction::Hide,
        Ok(false) | Err(_) => CloseAction::Exit,
    }
}

/// A login launch starts hidden when the setting is on, unless the dashboard still has to
/// tell the user that Scribe v2 became Scribe v3.
pub fn dashboard_visible_at_start(launched_at_login: bool, runtime: &EchoRuntime) -> bool {
    !(launched_at_login && runtime.run_in_background().unwrap_or(false))
        || runtime.moved_from_scribe_v2().unwrap_or(false)
}

/// Echo shows in the macOS Dock while the dashboard is visible. A hidden dashboard
/// keeps the Dock icon when there is no menu bar icon, because the Dock click is then
/// one of the few ways back.
pub fn dock_icon_visible(dashboard_visible: bool, tray_present: bool) -> bool {
    dashboard_visible || !tray_present
}

pub fn tray_present<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.tray_by_id(TRAY_ID).is_some()
}

/// Switches the macOS activation policy: Regular shows the Dock icon and the app menu,
/// Accessory hides both and keeps Echo out of Cmd+Tab. A failure is logged and the
/// caller carries on, so the dashboard still shows or hides.
#[cfg(target_os = "macos")]
pub fn apply_dock_visibility<R: Runtime>(app: &AppHandle<R>, visible: bool) {
    use tauri::ActivationPolicy;
    let policy = if visible {
        ActivationPolicy::Regular
    } else {
        ActivationPolicy::Accessory
    };
    if let Err(error) = app.set_activation_policy(policy) {
        log::warn!("Could not set the Dock icon visible to {visible}: {error}");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn apply_dock_visibility<R: Runtime>(_app: &AppHandle<R>, _visible: bool) {}

fn present_dashboard<R: Runtime>(app: &AppHandle<R>, dashboard: &WebviewWindow<R>) {
    apply_dock_visibility(app, true);
    let shown = dashboard
        .show()
        .and_then(|()| dashboard.unminimize())
        .and_then(|()| dashboard.set_focus());
    if let Err(error) = shown {
        log::warn!("Could not show the dashboard: {error}");
    }
}

/// The one way Echo brings the dashboard back: tray Open Echo, a Windows left-click,
/// a macOS Dock click, a second launch, a failed tray update open and a normal start
/// all use it. When the dashboard already exists it presents synchronously. When a
/// hidden login launch deferred the dashboard, one worker builds and configures it on
/// `spawn_blocking` (avoiding Windows WebView2 deadlocks in synchronous event handlers),
/// then switches macOS to Regular and shows, unminimizes and focuses it.
pub fn show_dashboard<R: Runtime>(app: &AppHandle<R>) {
    let _ = open_dashboard(app);
}

pub(crate) fn open_dashboard<R: Runtime>(
    app: &AppHandle<R>,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let existing = {
        let deferred = app.state::<DeferredDashboard>();
        let phase = deferred.lock();
        if *phase == DeferredDashboardPhase::Building {
            return None;
        }
        app.get_webview_window(DASHBOARD_LABEL)
    };
    if let Some(dashboard) = existing {
        present_dashboard(app, &dashboard);
        return None;
    }
    let guard = DashboardBuildGuard::try_begin(app)?;
    Some(tauri::async_runtime::spawn_blocking(move || {
        let handle = guard.app.clone();
        match app_setup::build_and_configure_dashboard(&handle) {
            Ok(dashboard) => {
                guard.complete();
                present_dashboard(&handle, &dashboard);
            }
            Err(error) => {
                log::warn!("Could not build the dashboard: {error}");
            }
        }
    }))
}

/// Adds the tray icon when the setting is on and removes it when off. Safe to call
/// with an unchanged value. A tray that cannot be built leaves the setting on, so a
/// close still hides; the Dock, a relaunch or a second launch brings the dashboard back.
pub fn apply_run_in_background(app: &AppHandle, on: bool) {
    if !on {
        // Tauri drops the icon with the last handle; none is kept here.
        app.remove_tray_by_id(TRAY_ID);
        return;
    }
    if app.tray_by_id(TRAY_ID).is_some() {
        return;
    }
    if let Err(error) = build_tray(app) {
        log::warn!("Could not create the background tray icon: {error}");
    }
}

/// Registered once on the app builder: Tauri adds a tray builder's menu handler to the
/// app-wide list on every build, so a per-tray handler would repeat after each toggle.
/// The handler also receives app-menu events, which it ignores.
pub fn handle_menu_event<R: Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    let _ = dispatch_menu_event(app, event);
}

pub(crate) fn dispatch_menu_event<R: Runtime>(
    app: &AppHandle<R>,
    event: MenuEvent,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    match event.id().as_ref() {
        OPEN_MENU_ID => open_dashboard(app),
        UPDATE_MENU_ID => {
            // A browser that could not open leaves the address in the dashboard, so show it.
            let requested = updater::request_update(app);
            if matches!(requested.status, UpdateStatus::DownloadPageFailed { .. }) {
                return open_dashboard(app);
            }
            None
        }
        QUIT_MENU_ID => {
            app.exit(0);
            None
        }
        _ => None,
    }
}

/// Rebuilds the menu of the existing tray after an update status change. Without a
/// tray, as when background mode is off, it does nothing.
pub fn refresh_tray_menu(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Err(error) = tray_menu(app).and_then(|menu| tray.set_menu(Some(menu))) {
        log::warn!("Could not refresh the tray menu: {error}");
    }
}

#[derive(Debug, Eq, PartialEq)]
enum TrayEntry {
    Item {
        id: &'static str,
        text: &'static str,
        enabled: bool,
    },
    Separator,
}

fn tray_entries(offer: TrayOffer) -> Vec<TrayEntry> {
    let item = |id, text, enabled| TrayEntry::Item { id, text, enabled };
    let mut entries = vec![item(OPEN_MENU_ID, "Open Echo", true)];
    match offer {
        TrayOffer::Hidden => {}
        TrayOffer::Enabled => entries.push(item(UPDATE_MENU_ID, "Update Echo", true)),
        TrayOffer::Disabled => entries.push(item(UPDATE_MENU_ID, "Updating Echo…", false)),
        TrayOffer::DownloadPage => {
            entries.push(item(UPDATE_MENU_ID, "Download Echo Update", true));
        }
    }
    entries.push(TrayEntry::Separator);
    entries.push(item(QUIT_MENU_ID, "Quit Echo", true));
    entries
}

fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    for entry in tray_entries(updater::tray_offer(app)) {
        match entry {
            TrayEntry::Item { id, text, enabled } => {
                menu.append(&MenuItem::with_id(app, id, text, enabled, None::<&str>)?)?;
            }
            TrayEntry::Separator => menu.append(&PredefinedMenuItem::separator(app)?)?,
        }
    }
    Ok(menu)
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = tray_menu(app)?;
    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(tray_image(app))
        .tooltip("Echo")
        .menu(&menu);
    #[cfg(target_os = "macos")]
    let tray = tray.icon_as_template(true);
    #[cfg(target_os = "windows")]
    let tray = tray
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_dashboard(tray.app_handle());
            }
        });
    tray.build(app)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn tray_image(_app: &AppHandle) -> Image<'static> {
    tauri::include_image!("icons/tray/macos-template.png")
}

/// Linux panels draw app indicators in full color at roughly 22-24 px.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn tray_image(_app: &AppHandle) -> Image<'static> {
    tauri::include_image!("icons/tray/windows-32.png")
}

/// Picks the frame once, from the dashboard's scale when the icon is built, falling
/// back to the overlay's scale when a hidden login launch has not built the dashboard
/// yet; a later DPI change does not re-cut it.
#[cfg(target_os = "windows")]
fn tray_image(app: &AppHandle) -> Image<'static> {
    let scale = [DASHBOARD_LABEL, OVERLAY_LABEL]
        .into_iter()
        .find_map(|label| {
            app.get_webview_window(label)
                .and_then(|window| window.scale_factor().ok())
        })
        .unwrap_or(1.0);
    if scale >= 1.5 {
        tauri::include_image!("icons/tray/windows-32.png")
    } else {
        tauri::include_image!("icons/tray/windows-16.png")
    }
}

#[cfg(test)]
#[path = "background_mode_tests.rs"]
mod tests;
