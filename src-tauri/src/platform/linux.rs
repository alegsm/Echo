//! Linux platform support.
//!
//! X11 sessions get a full native path: XInput2 raw key events for the Control+Super
//! hold-to-talk chord and XTest for the paste keystroke. Wayland does not let ordinary
//! clients observe or synthesize global input, so there Echo reads `/dev/input` when the
//! user may (membership in the `input` group) and pastes through `wtype` or `ydotool`
//! when either is installed. Linux has no per-app microphone, accessibility or input
//! monitoring consent outside sandboxes, so those report `not_required`. URLs open
//! through `xdg-open`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub(super) mod clipboard;
mod evdev;
mod hotkey;
mod paste;
mod x11;

pub use hotkey::{
    native_modifier_available, set_fn_hotkey_capture_enabled, start_modifier_monitor,
};
pub type NativeModifierMonitor = hotkey::NativeModifierMonitor;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Session {
    X11,
    Wayland,
}

/// The display protocol of the user's session, independent of the GDK backend Echo's own
/// windows use (they may run through XWayland).
pub(super) fn session() -> Session {
    session_from(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()),
    )
}

fn session_from(kind: Option<&str>, has_wayland_display: bool) -> Session {
    match kind.map(str::to_ascii_lowercase).as_deref() {
        Some("wayland") => Session::Wayland,
        Some("x11") => Session::X11,
        _ if has_wayland_display => Session::Wayland,
        _ => Session::X11,
    }
}

pub fn microphone_permission_status() -> String {
    "not_required".to_string()
}

pub fn request_microphone_permission() -> Result<String, String> {
    Ok(microphone_permission_status())
}

pub fn paste_clipboard() -> Result<(), String> {
    paste::paste(session())
}

pub fn accessibility_permission_status() -> String {
    "not_required".to_string()
}

pub fn request_accessibility_permission() -> String {
    accessibility_permission_status()
}

pub fn input_monitoring_permission_status() -> String {
    "not_required".to_string()
}

pub fn open_privacy_settings(kind: &str) -> Result<(), String> {
    Err(format!(
        "Linux has no system privacy settings for {kind}. Check your desktop's sound settings or PipeWire/PulseAudio configuration."
    ))
}

/// Opens `url` with the desktop's default handler. `xdg-open` comes from an absolute
/// `PATH` entry and receives the URL as its only argument, with no shell. When Echo runs
/// from its AppImage, `xdg-open` and the browser it starts get the environment without the
/// AppImage's own entries (`without_appdir`). The call returns once the helper has
/// started, because callers run on the main thread and `xdg-open` can wait for as long as
/// the browser it starts runs; a named thread waits for it and logs a failed exit, which
/// is not shown to the user.
pub fn open_url(url: &str) -> Result<(), String> {
    let appdir = std::env::current_exe()
        .ok()
        .and_then(|exe| running_appdir(&exe, std::env::var_os("APPDIR")));
    let environment = appdir
        .map(|appdir| without_appdir(&appdir, std::env::vars_os()))
        .unwrap_or_default();
    open_with_xdg_open(url, std::env::var_os("PATH").as_deref(), &environment)
}

/// The AppImage mount Echo runs from: `APPDIR` when it is non-empty and holds the running
/// executable, the rule `login_exe` applies. A `.deb` Echo started from another AppImage
/// app inherits that app's `APPDIR` and gets None.
fn running_appdir(exe: &Path, appdir: Option<OsString>) -> Option<PathBuf> {
    let appdir = PathBuf::from(appdir.filter(|appdir| !appdir.is_empty())?);
    exe.starts_with(&appdir).then_some(appdir)
}

/// An AppImage's AppRun and GTK hook put the mount first in `LD_LIBRARY_PATH`, `PATH`,
/// `XDG_DATA_DIRS` and similar lists, and point GTK, GIO, GStreamer and Python at it. A
/// browser started with them loads Echo's bundled libraries, and system tools its launcher
/// runs fail when those are older than the system's: on Debian 13, Chromium's launcher
/// runs `findmnt`, which refuses the bundled libmount. Each variable holding an entry inside
/// `appdir` is therefore given without those entries, or removed (None) when nothing is
/// left. Empty entries go too: AppRun leaves a trailing `:`, and an empty `PATH` entry
/// means the working directory. Variables without such an entry are not listed.
fn without_appdir(
    appdir: &Path,
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, Option<OsString>)> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let inside = |entry: &[u8]| Path::new(OsStr::from_bytes(entry)).starts_with(appdir);
    variables
        .into_iter()
        .filter_map(|(name, value)| {
            let entries: Vec<&[u8]> = value.as_bytes().split(|byte| *byte == b':').collect();
            if !entries.iter().any(|entry| inside(entry)) {
                return None;
            }
            let kept: Vec<&[u8]> = entries
                .into_iter()
                .filter(|entry| !entry.is_empty() && !inside(entry))
                .collect();
            Some((
                name,
                (!kept.is_empty()).then(|| OsString::from_vec(kept.join(&b':'))),
            ))
        })
        .collect()
}

fn open_with_xdg_open(
    url: &str,
    path: Option<&OsStr>,
    environment: &[(OsString, Option<OsString>)],
) -> Result<(), String> {
    let program = find_in_path("xdg-open", path)
        .ok_or("xdg-open was not found on PATH. Install xdg-utils.")?;
    let mut command = Command::new(program);
    for (name, value) in environment {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let child = command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("xdg-open could not start: {error}"))?;
    reap_in_background(child);
    Ok(())
}

/// If the thread cannot start, the child is dropped unwaited and the system reaps it
/// when Echo exits.
fn reap_in_background(mut child: Child) {
    let spawned = std::thread::Builder::new()
        .name("echo-xdg-open".to_owned())
        .spawn(move || match child.wait() {
            Ok(status) if status.success() => {}
            Ok(status) => log::warn!("xdg-open exited with {status}"),
            Err(error) => log::warn!("xdg-open could not be waited for: {error}"),
        });
    if let Err(error) = spawned {
        log::warn!("xdg-open is not waited for: {error}");
    }
}

/// Resolves a helper to an absolute path from the absolute entries of `path`, a `PATH`
/// value, so a relative entry such as `.` can never pick a file from the working
/// directory. Only an executable regular file counts.
pub(super) fn find_in_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn session_prefers_the_declared_type_then_wayland_display() {
        assert_eq!(session_from(Some("wayland"), false), Session::Wayland);
        assert_eq!(session_from(Some("X11"), true), Session::X11);
        assert_eq!(session_from(Some("tty"), true), Session::Wayland);
        assert_eq!(session_from(None, false), Session::X11);
    }

    /// A new empty directory for one test's fixtures, with the named subdirectories.
    fn fixture_directory<const N: usize>(label: &str, children: [&str; N]) -> [PathBuf; N] {
        let root =
            std::env::temp_dir().join(format!("echo-linux-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        children.map(|child| {
            let directory = root.join(child);
            std::fs::create_dir(&directory).unwrap();
            directory
        })
    }

    fn write_file(path: &Path, contents: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn path_value(entries: &[PathBuf]) -> std::ffi::OsString {
        std::env::join_paths(entries).unwrap()
    }

    /// `directory` as a PATH entry relative to the working directory, so a resolver
    /// that accepted relative entries would find what is inside it.
    fn relative_entry(directory: &Path) -> PathBuf {
        let depth = std::env::current_dir().unwrap().components().count() - 1;
        let mut relative: PathBuf = std::iter::repeat_n("..", depth).collect();
        relative.push(directory.strip_prefix("/").unwrap());
        assert!(relative.is_relative() && relative.is_dir());
        relative
    }

    // Keep: helpers resolve from absolute PATH entries only, and only as executable
    // regular files; the first match wins.
    #[test]
    fn find_in_path_returns_absolute_executables_only() {
        let [plain, relative, first, second] =
            fixture_directory("find", ["plain", "relative", "first", "second"]);
        write_file(&plain.join("helper"), "#!/bin/sh\n", 0o644);
        for directory in [&relative, &first, &second] {
            write_file(&directory.join("helper"), "#!/bin/sh\n", 0o755);
        }
        std::fs::create_dir(first.join("helper-directory")).unwrap();
        let found =
            |entries: &[PathBuf], name: &str| find_in_path(name, Some(&path_value(entries)));

        let in_second = Some(second.join("helper"));
        assert_eq!(
            found(&[first.clone(), second.clone()], "helper"),
            Some(first.join("helper"))
        );
        assert_eq!(found(&[plain.clone(), second.clone()], "helper"), in_second);
        assert_eq!(
            found(&[relative_entry(&relative), second.clone()], "helper"),
            in_second
        );
        assert_eq!(found(&[relative_entry(&relative)], "helper"), None);
        assert_eq!(found(std::slice::from_ref(&plain), "helper"), None);
        assert_eq!(
            found(std::slice::from_ref(&first), "helper-directory"),
            None
        );
        assert_eq!(found(std::slice::from_ref(&first), "missing"), None);
        assert_eq!(find_in_path("helper", None), None);
        std::fs::remove_dir_all(first.parent().unwrap()).unwrap();
    }

    // Keep: only the AppImage Echo runs from counts, and from the AppImage's environment
    // a started program gets every list without the mount's entries, so it loads no
    // bundled library and runs no bundled tool; everything else is left as it is.
    #[test]
    fn programs_started_from_the_appimage_get_the_environment_without_it() {
        let mount = Path::new("/tmp/.mount_EchoX");
        let exe = mount.join("usr/bin/echostt");
        let appdir = |value: &str| Some(OsString::from(value));
        assert_eq!(
            running_appdir(&exe, appdir("/tmp/.mount_EchoX")),
            Some(mount.to_path_buf())
        );
        for (case, exe, value) in [
            (
                ".deb Echo from another AppImage",
                Path::new("/usr/bin/echostt"),
                appdir("/tmp/.mount_EchoX"),
            ),
            ("lookalike mount", exe.as_path(), appdir("/tmp/.mount_Echo")),
            ("empty", exe.as_path(), appdir("")),
            ("unset", exe.as_path(), None),
        ] {
            assert_eq!(running_appdir(exe, value), None, "{case}");
        }

        let variables = [
            (
                "LD_LIBRARY_PATH",
                "/tmp/.mount_EchoX/usr/lib/:/tmp/.mount_EchoX/lib/x86_64-linux-gnu/:",
            ),
            ("PATH", "/tmp/.mount_EchoX/usr/bin/:/usr/local/bin:/usr/bin"),
            (
                "XDG_DATA_DIRS",
                "/tmp/.mount_EchoX/usr/share/:/tmp/.mount_EchoX//usr/share:/usr/share:",
            ),
            ("GTK_PATH", "/tmp/.mount_EchoX//usr/lib/gtk-3.0"),
            ("APPDIR", "/tmp/.mount_EchoX"),
            ("HOME", "/home/me"),
            ("DISPLAY", ":0"),
            ("OTHER_APP", "/tmp/.mount_EchoXY/usr/lib:"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let expected = [
            ("LD_LIBRARY_PATH", None),
            ("PATH", Some("/usr/local/bin:/usr/bin")),
            ("XDG_DATA_DIRS", Some("/usr/share")),
            ("GTK_PATH", None),
            ("APPDIR", None),
        ]
        .map(|(name, value)| (OsString::from(name), value.map(OsString::from)));
        assert_eq!(without_appdir(mount, variables), expected);
    }

    // Keep: the download page reaches xdg-open as exactly one argument, byte for byte,
    // with no shell to split it or run the command it carries, and with the given
    // environment changes. A helper that is missing, only on a relative entry, not
    // executable or not runnable is an error and runs nothing; a helper that fails after
    // it started still counts as opened.
    #[test]
    fn open_url_passes_the_url_to_xdg_open_without_a_shell() {
        let [record, bin, relative, plain, broken, failing, empty] = fixture_directory(
            "open",
            [
                "record", "bin", "relative", "plain", "broken", "failing", "empty",
            ],
        );
        // Writes its first argument, two variables and its argument count, each renamed
        // into place whole; the count comes last.
        let recorder = format!(
            "#!/bin/sh\nprintf %s \"$1\" > '{0}/argv.tmp' && mv '{0}/argv.tmp' '{0}/argv'\nprintf %s \"${{HOME-unset}}|${{ECHO_TEST_LIST-unset}}\" > '{0}/env.tmp' && mv '{0}/env.tmp' '{0}/env'\nprintf %s \"$#\" > '{0}/argc.tmp' && mv '{0}/argc.tmp' '{0}/argc'\n",
            record.display()
        );
        for directory in [&bin, &relative] {
            write_file(&directory.join("xdg-open"), &recorder, 0o755);
        }
        write_file(&plain.join("xdg-open"), &recorder, 0o644);
        write_file(&broken.join("xdg-open"), "not a program", 0o755);
        write_file(&failing.join("xdg-open"), "#!/bin/sh\nexit 3\n", 0o755);
        let marker = record.join("pwned");
        let url = format!(
            "https://github.com/alegsm/Echo/releases/latest?q=a b;$(touch {})",
            marker.display()
        );
        let open =
            |directory: PathBuf| open_with_xdg_open(&url, Some(&path_value(&[directory])), &[]);

        for (case, directory) in [
            ("relative entry", relative_entry(&relative)),
            ("not executable", plain),
            ("not runnable", broken),
            ("missing", empty),
        ] {
            assert!(open(directory).is_err(), "{case}");
        }
        assert!(!record.join("argv").exists(), "a refused helper ran");
        assert_eq!(open(failing), Ok(()));

        assert!(
            std::env::var_os("HOME").is_some(),
            "the removal needs HOME set"
        );
        let environment = [
            (OsString::from("HOME"), None),
            (
                OsString::from("ECHO_TEST_LIST"),
                Some(OsString::from("/opt/lib")),
            ),
        ];
        open_with_xdg_open(&url, Some(&path_value(&[bin])), &environment).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !record.join("argc").exists() {
            assert!(std::time::Instant::now() < deadline, "xdg-open never ran");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(record.join("argc")).unwrap(), "1");
        assert_eq!(std::fs::read(record.join("argv")).unwrap(), url.as_bytes());
        assert_eq!(
            std::fs::read_to_string(record.join("env")).unwrap(),
            "unset|/opt/lib"
        );
        assert!(!marker.exists(), "the URL ran as a command");
        std::fs::remove_dir_all(record.parent().unwrap()).unwrap();
    }

    /// Run with an X server, xdotool and xclip:
    /// `xvfb-run -a cargo test linux_x11 -- --ignored --test-threads=1`
    #[test]
    #[ignore = "needs an X server, xdotool and xclip"]
    fn linux_x11_chord_clipboard_and_paste_work_end_to_end() {
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::set_var("XDG_SESSION_TYPE", "x11");
        x11::ACCEPT_SYNTHETIC.store(true, std::sync::atomic::Ordering::SeqCst);
        let xdotool = |args: &[&str]| {
            assert!(Command::new("xdotool")
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        let xclip = |args: &[&str]| {
            let output = Command::new("xclip").args(args).output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        };

        // Chord: either Control with either Super, observed through XInput2 raw events.
        let (pressed_tx, pressed) = mpsc::channel();
        let (health_tx, health) = mpsc::channel();
        let monitor = start_modifier_monitor(
            move |is_pressed| pressed_tx.send(is_pressed).unwrap(),
            move |available| health_tx.send(available).unwrap(),
        )
        .unwrap();
        assert_eq!(health.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert!(native_modifier_available());
        set_fn_hotkey_capture_enabled(true);
        xdotool(&["keydown", "Control_L", "keydown", "Super_L"]);
        assert_eq!(pressed.recv_timeout(Duration::from_secs(2)), Ok(true));
        xdotool(&["keyup", "Super_L"]);
        assert_eq!(pressed.recv_timeout(Duration::from_secs(2)), Ok(false));
        xdotool(&[
            "keyup",
            "Control_L",
            "keydown",
            "Super_R",
            "keydown",
            "Control_R",
        ]);
        assert_eq!(pressed.recv_timeout(Duration::from_secs(2)), Ok(true));
        xdotool(&["keyup", "Control_R", "keyup", "Super_R"]);
        assert_eq!(pressed.recv_timeout(Duration::from_secs(2)), Ok(false));
        // A lone modifier is not the chord.
        xdotool(&["keydown", "Control_L", "keyup", "Control_L"]);
        assert!(pressed.recv_timeout(Duration::from_millis(300)).is_err());
        // Echo's own XTest paste must never look like the chord, even while capture is on.
        x11::ACCEPT_SYNTHETIC.store(false, std::sync::atomic::Ordering::SeqCst);
        xdotool(&[
            "keydown",
            "Control_L",
            "keydown",
            "Super_L",
            "keyup",
            "Super_L",
            "keyup",
            "Control_L",
        ]);
        assert!(pressed.recv_timeout(Duration::from_millis(300)).is_err());
        monitor.shutdown();
        assert_eq!(health.recv_timeout(Duration::from_secs(2)), Ok(false));
        assert!(!native_modifier_available());

        // Clipboard: protected publication, history hint, and owned restoration.
        let previous = "what the user had copied";
        clipboard::publish_protected(previous).unwrap();
        let generation = clipboard::publish_protected("dictated text").unwrap();
        assert_eq!(xclip(&["-o", "-selection", "clipboard"]), "dictated text");
        assert!(xclip(&["-o", "-selection", "clipboard", "-t", "TARGETS"])
            .contains("x-kde-passwordManagerHint"));
        assert_eq!(clipboard::snapshot(), Ok("dictated text".to_string()));
        clipboard::restore_if_owned(previous, "dictated text", generation).unwrap();
        assert_eq!(xclip(&["-o", "-selection", "clipboard"]), previous);
        // A stale generation leaves a newer clipboard alone.
        let newer = clipboard::publish_protected("newer").unwrap();
        clipboard::restore_if_owned(previous, "newer", newer - 1).unwrap();
        assert_eq!(xclip(&["-o", "-selection", "clipboard"]), "newer");

        // Paste: XTest accepts the full Control+V batch, including held-modifier recovery.
        xdotool(&["keydown", "Shift_L"]);
        paste_clipboard().unwrap();
        xdotool(&["keyup", "Shift_L"]);
    }
}
