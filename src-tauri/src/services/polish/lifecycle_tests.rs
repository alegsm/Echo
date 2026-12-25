use super::super::{
    cases::CASES,
    files::copy_fixture,
    owner::self_executable,
    trial::{grade, Grade},
};
use super::*;
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::symlink,
        net::{UnixDatagram, UnixListener},
    },
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

impl super::super::files::Store {
    pub fn synthetic(&mut self) {
        self.model = (
            "test.gguf",
            5,
            "9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4",
        );
        self.runtime = &[
            (
                "llama-server",
                16,
                "087bf5ca75c48138e467aae95a7822de0e76437105bbfdd2163148d047e445db",
            ),
            (
                "one.dylib",
                3,
                "76b5a357391276b282a516f54f48ef3c207f46d8192dc58c208d5183d38415f8",
            ),
            ("alias", 0, "one.dylib"),
        ];
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    service: Polish,
    engine: Arc<Supervisor>,
    events: mpsc::Receiver<Envelope>,
}
impl Fixture {
    fn new(hook: impl Fn(&Envelope) + Send + Sync + 'static) -> Self {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::create_dir(temp.path().join("polish")).unwrap();
        fs::create_dir(temp.path().join("run")).unwrap();
        let (tx, events) = mpsc::channel();
        let engine = Arc::new(Supervisor::default());
        let mut service = Polish::new(temp.path().into(), engine.clone(), move |e| {
            hook(&e);
            let _ = tx.send(e);
        });
        service.fixture().scratch = temp.path().join("run");
        Self {
            temp,
            service,
            engine,
            events,
        }
    }
    fn synthetic(hook: impl Fn(&Envelope) + Send + Sync + 'static) -> Self {
        let mut f = Self::new(hook);
        let store = f.service.fixture();
        store.synthetic();
        let import = f.path("polish/import");
        fs::create_dir_all(import.join("b13171")).unwrap();
        fs::write(import.join("test.gguf"), "model").unwrap();
        fs::write(import.join("b13171/llama-server"), "synthetic runner").unwrap();
        fs::write(import.join("b13171/one.dylib"), "lib").unwrap();
        symlink("one.dylib", import.join("b13171/alias")).unwrap();
        f
    }
    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }
    fn status(&self) -> Envelope {
        self.service.request(Action::Read, "").unwrap()
    }
    fn settled(&self, after: u64) -> Envelope {
        let until = Instant::now() + Duration::from_secs(75);
        loop {
            let event = self
                .events
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .unwrap();
            if event.sequence > after && event.operation_id.is_none() {
                return event;
            }
        }
    }
    fn action(&self, action: Action, previous: &Envelope) -> Envelope {
        let event = self.service.request(action, &previous.generation).unwrap();
        if event.operation_id.is_some() {
            self.settled(event.sequence)
        } else {
            event
        }
    }
    fn setup(&self) -> Envelope {
        let status = self.status();
        assert!(!status.selected && !status.installed && self.service.ready().is_none());
        let installed = self.action(Action::Setup, &status);
        assert!(
            installed.installed && !installed.selected,
            "{:?}",
            installed.error_code
        );
        assert!(self.service.ready().is_none());
        assert!(self.path("run").read_dir().unwrap().next().is_none());
        installed
    }
    fn assert_runner_gone(&self, pid: u32) {
        // SAFETY: Signal zero probes only the child PID returned by spawn.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
    fn assert_reaped(&self, pid: u32) {
        self.assert_runner_gone(pid);
        assert!(self.path("run").read_dir().unwrap().next().is_none());
    }
    fn mock_socket(&self) -> UnixListener {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < until);
            if let Some(entry) = self.path("run").read_dir().unwrap().next() {
                let path = entry.unwrap().path();
                if self.path("started").exists() {
                    return UnixListener::bind(path.join("echo.sock")).unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.close();
        self.service.wait();
    }
}

#[test]
fn imports_are_read_only_and_exchanged_entries_are_never_removed() {
    let f = Fixture::synthetic(|_| {});
    let status = f.setup();
    let path = f.path("polish/installed/one.dylib");
    fs::rename(&path, f.path("old")).unwrap();
    fs::write(&path, "lib").unwrap();
    let changed = f.action(Action::Remove, &status);
    assert_eq!(changed.error_code, Some("installation_changed"));
    assert!(!changed.installed);
    assert_eq!(f.status().generation, changed.generation);
    assert_eq!(f.status().sequence, changed.sequence);
    assert_ne!(changed.generation, status.generation);
    assert_eq!(
        f.service
            .request(Action::Use, &status.generation)
            .unwrap_err(),
        "stale_generation"
    );
    assert_eq!(fs::read(path).unwrap(), b"lib");
    assert_eq!(
        fs::read(f.path("polish/import/test.gguf")).unwrap(),
        b"model"
    );
}

#[test]
fn setup_refuses_redirects_extra_libraries_hard_links_and_wrong_bytes() {
    for case in ["alias", "extra", "hard", "hash", "model", "root", "runner"] {
        let f = Fixture::synthetic(|_| {});
        let import = f.path("polish/import");
        let lib = import.join("b13171/one.dylib");
        match case {
            "alias" => {
                let alias = import.join("b13171/alias");
                fs::remove_file(&alias).unwrap();
                symlink("../test.gguf", alias).unwrap();
            }
            "extra" => fs::write(import.join("b13171/extra.dylib"), "x").unwrap(),
            "hard" => fs::hard_link(&lib, f.path("other")).unwrap(),
            "hash" => fs::write(&lib, "bad").unwrap(),
            "model" => fs::write(import.join("test.gguf"), "other").unwrap(),
            "runner" => fs::write(import.join("b13171/llama-server"), [0u8; 16]).unwrap(),
            _ => {
                fs::rename(&import, f.path("original")).unwrap();
                symlink(f.path("original"), &import).unwrap();
            }
        }
        let failed = f.action(Action::Setup, &f.status());
        assert!(!failed.installed && !failed.selected);
        assert_eq!(failed.error_code, Some("invalid_files"), "{case}");
        assert!(!f.path("polish/installed").exists());
        assert_eq!(f.path("polish").read_dir().unwrap().count(), 1);
    }
    let f = Fixture::synthetic(|_| {});
    let old = f.setup();
    fs::write(f.path("polish/installed/test.gguf"), "other").unwrap();
    let failed = f.status();
    assert!(!failed.installed);
    assert_eq!(failed.error_code, Some("invalid_files"));
    assert_ne!(failed.generation, old.generation);
    let _ = f.events.try_iter().count();
    let repeated = f.status();
    assert_eq!(repeated.generation, failed.generation);
    assert_eq!(repeated.sequence, failed.sequence);
    assert!(f.events.try_recv().is_err());
    fs::rename(f.path("polish/installed"), f.path("damaged")).unwrap();
    let missing = f.status();
    assert_eq!(missing.state, "missing");
    assert_ne!(missing.generation, failed.generation);
    assert!(f.action(Action::Setup, &missing).installed);
    assert_eq!(fs::read(f.path("damaged/test.gguf")).unwrap(), b"other");
}

#[test]
fn wrong_state_does_not_report_file_corruption() {
    let f = Fixture::synthetic(|_| {});
    let missing = f.status();
    for action in [Action::Use, Action::Remove] {
        assert_eq!(
            f.service.request(action, &missing.generation).unwrap_err(),
            "import_missing"
        );
    }
    let installed = f.setup();
    assert_eq!(
        f.service
            .request(Action::Setup, &installed.generation)
            .unwrap_err(),
        "busy"
    );
    assert_eq!(f.status().sequence, installed.sequence);
}

#[test]
fn setup_publication_rechecks_admission_serial_and_cancellation() {
    for cancel in [true, false] {
        let (tx, rx) = mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let wait = barrier.clone();
        let f = Fixture::synthetic(move |e| {
            if e.progress == Some(100) {
                tx.send(()).unwrap();
                wait.wait();
            }
        });
        let initial = f.status();
        let active = f.engine.admit(None).unwrap();
        assert_eq!(
            f.service
                .request(Action::Setup, &initial.generation)
                .unwrap_err(),
            "busy"
        );
        drop(active);
        let event = f
            .service
            .request(Action::Setup, &initial.generation)
            .unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let mount = f.status();
        assert!(mount.sequence > event.sequence);
        assert_eq!(mount.operation_id, event.operation_id);
        assert_eq!(mount.progress, Some(100));
        if cancel {
            f.service
                .request(Action::Cancel, event.operation_id.as_deref().unwrap())
                .unwrap();
        } else {
            drop(f.engine.admit(None).unwrap());
            assert_eq!(f.engine.epoch(), 0);
        }
        barrier.wait();
        let result = f.settled(mount.sequence);
        assert_eq!(result.error_code, (!cancel).then_some("busy"));
        assert!(!result.installed && !f.path("polish/installed").exists());
    }
}

fn serve(listener: &UnixListener, health: bool) {
    serve_for(listener, health, ModelId::Onivo, true)
}

fn serve_for(listener: &UnixListener, health: bool, id: ModelId, valid: bool) {
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let (mut stream, _) = loop {
        if let Ok(conn) = listener.accept() {
            break conn;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = [0u8; 8192];
    let n = stream.read(&mut bytes).unwrap();
    let data = std::str::from_utf8(&bytes[..n]).unwrap();
    assert!(data.starts_with(if health {
        "GET /health "
    } else {
        "POST /v1/chat/completions "
    }));
    let body = if health || !valid {
        "{}"
    } else if id == ModelId::S1 {
        assert!(data.contains("[Styling: semi-formal] [Structure: prose] [Context: general]"));
        r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"We open\nthe green door.\r\n"}}]}"#
    } else {
        r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"dictation\":\"We open\\nthe green door.\\r\\n\"}"}}]}"#
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
}

#[test]
fn explicit_use_warms_then_stop_off_crash_and_shutdown_reap() {
    for action in ["stop", "crash", "shutdown", "cancel", "capture"] {
        let f = Fixture::synthetic(|_| {});
        let installed = f.setup();
        let startup = f
            .service
            .request(Action::Use, &installed.generation)
            .unwrap();
        assert!(f.service.ready().is_none());
        let listener = f.mock_socket();
        if action == "cancel" {
            f.service
                .request(Action::Cancel, startup.operation_id.as_ref().unwrap())
                .unwrap();
            assert_eq!(f.settled(startup.sequence).state, "installed");
            assert!(f.path("run").read_dir().unwrap().next().is_none());
            continue;
        }
        serve(&listener, true);
        assert!(f.service.ready().is_none());
        if action == "capture" {
            drop(f.engine.admit(None).unwrap());
        }
        serve(&listener, false);
        let active = f.settled(startup.sequence);
        if action == "capture" {
            assert_eq!(active.error_code, Some("busy"));
            assert!(f.service.ready().is_none());
            continue;
        }
        assert!(active.selected && active.state == "active");
        let ready = f.service.ready().unwrap();
        let pid = f.service.pid().unwrap();
        assert_eq!(
            f.service
                .request(Action::Remove, &active.generation)
                .unwrap_err(),
            "busy"
        );
        match action {
            "stop" => {
                let tentative = std::thread::scope(|scope| {
                    scope.spawn(|| serve(&listener, false));
                    tauri::async_runtime::block_on(ready.correct(
                        "we open the green door",
                        vec![],
                        Some("en"),
                    ))
                    .unwrap()
                });
                let stopped = f.action(Action::Stop, &active);
                assert!(stopped.selected && stopped.installed);
                assert!(tentative.into_live_text().is_none());
                let off = f.action(Action::Off, &stopped);
                assert!(!off.selected && off.installed);
                assert_eq!(f.action(Action::Remove, &off).state, "missing");
                assert!(f.path("polish/import/test.gguf").exists());
            }
            "crash" => {
                // SAFETY: The live synthetic child is owned by this test.
                assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
                assert_eq!(f.settled(active.sequence).error_code, Some("engine_lost"));
            }
            _ => {
                f.service.close();
                f.service.wait();
            }
        }
        assert!(ready.cancel.cancelled());
        assert!(f.service.ready().is_none());
        f.assert_reaped(pid);
    }
}

#[test]
fn use_after_launch_symlink_is_removed() {
    const CHILD: &str = "ECHO_TEST_SYMLINK_LAUNCH";
    if std::env::var_os(CHILD).is_some() {
        let f = Fixture::synthetic(|_| {});
        let installed = f.setup();
        let mut go = [0];
        std::io::stdin().read_exact(&mut go).unwrap();
        assert_eq!(go, *b"G");
        let startup = f
            .service
            .request(Action::Use, &installed.generation)
            .unwrap();
        let listener = f.mock_socket();
        serve(&listener, true);
        serve(&listener, false);
        let active = f.settled(startup.sequence);
        assert_eq!(active.state, "active");
        let pid = f.service.pid().unwrap();
        f.action(Action::Stop, &active);
        f.assert_reaped(pid);
        return;
    }

    let temp = tempfile::tempdir_in("/private/tmp").unwrap();
    let alias = temp.path().join("launch");
    symlink(self_executable().unwrap(), &alias).unwrap();
    let mut host = std::process::Command::new(&alias)
        .env_clear()
        .env(CHILD, "1")
        .stdin(std::process::Stdio::piped())
        .args([
            "--exact",
            "services::polish::manager::tests::use_after_launch_symlink_is_removed",
        ])
        .spawn()
        .unwrap();
    fs::remove_file(alias).unwrap();
    host.stdin.take().unwrap().write_all(b"G").unwrap();
    assert!(host.wait().unwrap().success());
}

#[test]
fn synthetic_runner() {
    if std::env::var_os("ECHO_TEST_RUNNER").is_some() {
        fs::write("../../started", []).unwrap();
        std::thread::sleep(Duration::from_secs(12));
    }
}

#[test]
fn abrupt_exit_reaps_runner_and_preserves_imports() {
    const CHILD: &str = "ECHO_TEST_ABRUPT_EXIT";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::current_dir().unwrap();
        let mut service = Polish::new(root.clone(), Arc::new(Supervisor::default()), |_| {});
        service.fixture().scratch = root.join("run");
        service.fixture().synthetic();
        let installed = service.request(Action::Read, "").unwrap();
        service.request(Action::Use, &installed.generation).unwrap();
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            assert!(Instant::now() < until);
            if let Some(pid) = service.pid() {
                UnixDatagram::unbound()
                    .unwrap()
                    .send_to(&pid.to_be_bytes(), "active")
                    .unwrap();
                std::thread::sleep(Duration::from_secs(10));
                service.close();
                service.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    for foreign in [false, true] {
        let f = Fixture::synthetic(|_| {});
        f.setup();
        let active = UnixDatagram::bind(f.path("active")).unwrap();
        active
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut host = std::process::Command::new(self_executable().unwrap())
            .env_clear()
            .env(CHILD, "1")
            .current_dir(f.temp.path())
            .args([
                "--exact",
                "services::polish::manager::tests::abrupt_exit_reaps_runner_and_preserves_imports",
            ])
            .spawn()
            .unwrap();
        let listener = f.mock_socket();
        serve(&listener, true);
        serve(&listener, false);
        let mut bytes = [0; 4];
        assert_eq!(active.recv(&mut bytes).unwrap(), 4);
        let pid = u32::from_be_bytes(bytes);
        let run = f
            .path("run")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        if foreign {
            fs::write(run.join("unknown"), b"keep").unwrap();
        }
        host.kill().unwrap();
        assert!(!host.wait().unwrap().success());
        let until = Instant::now() + Duration::from_secs(4);
        let removed = if foreign {
            run.join("test.gguf")
        } else {
            run.clone()
        };
        while removed.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if foreign {
            f.assert_runner_gone(pid);
            assert_eq!(fs::read(run.join("unknown")).unwrap(), b"keep");
            assert_eq!(run.read_dir().unwrap().count(), 1);
        } else {
            f.assert_reaped(pid);
        }
        assert_eq!(
            fs::read(f.path("polish/import/test.gguf")).unwrap(),
            b"model"
        );
        assert!(f.status().installed);
    }
}

#[test]
#[ignore = "parent supplies a read-only, verified ONIVO fixture"]
fn trial_onivo_setup() {
    let source = std::env::var_os("ECHO_POLISH_FIXTURE").expect("ECHO_POLISH_FIXTURE");
    let f = Fixture::new(|_| {});
    copy_fixture(Path::new(&source), &f.path("polish")).unwrap();
    let start = Instant::now();
    let installed = f.setup();
    let setup = start.elapsed();
    let start = Instant::now();
    let active = f.action(Action::Use, &installed);
    let startup = start.elapsed();
    assert_eq!(active.state, "active", "{:?}", active.error_code);
    let pid = f.service.pid().unwrap();
    let ready = f.service.ready().unwrap();
    let mut timings = Vec::new();
    let mut grades = Vec::new();
    tauri::async_runtime::block_on(async {
        for case in CASES {
            let input = case.input();
            let start = Instant::now();
            let outcome = ready.run(&input).await;
            timings.push(start.elapsed());
            grades.push(grade(case, &input.text, &outcome));
        }
        assert!(ready
            .correct("we keep\nthese exact spaces", vec![], None)
            .await
            .is_none());
    });
    timings.sort_unstable();
    println!(
        "setup={setup:?} startup_and_unscored_warmup={startup:?} n={} median={:?} p90={:?}",
        timings.len(),
        timings[timings.len() / 2],
        timings[(9 * timings.len()).div_ceil(10) - 1]
    );
    use Grade::*;
    for kind in [
        Useful,
        Harmful,
        Untouched,
        UnjudgedEdit,
        Skipped,
        Timeout,
        Failed,
    ] {
        println!("{kind:?}={}", grades.iter().filter(|g| **g == kind).count());
    }
    let stopped = f.action(Action::Stop, &active);
    f.assert_reaped(pid);
    assert!(stopped.selected && stopped.installed && ready.cancel.cancelled());
    let off = f.action(Action::Off, &stopped);
    assert!(!off.selected);
    assert_eq!(f.action(Action::Remove, &off).state, "missing");
    assert_eq!(f.path("polish").read_dir().unwrap().count(), 1);
    assert!(f.path("polish/import").is_dir());
    assert!(grades.iter().any(|g| matches!(g, Useful | Untouched)));
    assert!(!grades.contains(&Harmful));
}

impl Fixture {
    fn dispatch(&self, action: Action, id: ModelId, previous: &Envelope) -> Envelope {
        self.service
            .request_model(action, id, &previous.models[id].generation)
            .unwrap()
    }
    fn apply(&self, action: Action, id: ModelId, previous: &Envelope) -> Envelope {
        let event = self.dispatch(action, id, previous);
        self.settled(event.sequence)
    }
    /// Installs `id` from a synthetic download, with nothing imported beside it.
    fn download(&mut self, id: ModelId) -> Envelope {
        fs::remove_dir_all(self.path("polish")).unwrap();
        let store = self.service.fixture();
        let archive = store.mock_archive();
        let mock = store.transport.clone();
        mock.push(200, vec![Some("model".into())], &[]);
        mock.push(200, vec![Some(archive)], &[]);
        let installed = self.apply(Action::Download, id, &self.status());
        assert!(installed.models[id].installed, "{installed:?}");
        installed
    }
    fn activate(&self, id: ModelId, previous: &Envelope, valid: bool) -> Envelope {
        let start = self.dispatch(Action::Use, id, previous);
        let listener = self.mock_socket();
        serve(&listener, true);
        serve_for(&listener, false, id, valid);
        self.settled(start.sequence)
    }
}

#[test]
fn independent_installs_reuse_runtime_and_only_successful_use_changes_selection() {
    use ModelId::*;
    for (first, second) in [(Onivo, S1), (S1, Onivo)] {
        let mut f = Fixture::synthetic(|_| {});
        fs::remove_dir_all(f.path("polish")).unwrap();
        let store = f.service.fixture();
        let archive = store.mock_archive();
        let mock = store.transport.clone();
        mock.push(200, vec![Some("model".into())], &[]);
        mock.push(200, vec![Some(archive.clone())], &[]);
        let initial = f.status();
        assert_eq!(
            f.service
                .request_model(Action::Download, first, &initial.models[second].generation)
                .unwrap_err(),
            "stale_generation"
        );
        let installing = f.dispatch(Action::Download, first, &initial);
        assert_eq!(
            installing.models[first].total_bytes,
            5 + archive.len() as u64
        );
        assert_eq!(installing.operation_model_id, Some(first));
        let installed = f.settled(installing.sequence);
        assert!(installed.models[first].installed, "{installed:?}");
        assert_eq!(installed.models[first].total_bytes, 0);
        assert!(installed.selected_model_id.is_none() && f.service.ready().is_none());
        let active = f.activate(first, &installed, true);
        assert_eq!(active.active_model_id, Some(first), "{active:?}");
        let ready = f.service.ready().unwrap();
        if first == S1 {
            assert_eq!(
                f.service
                    .request(Action::Stop, &active.generation)
                    .unwrap_err(),
                "busy"
            );
        }
        mock.push(200, vec![Some("model".into())], &[]);
        let other = f.dispatch(Action::Download, second, &active);
        assert_eq!(other.models[second].total_bytes, 5);
        let both = f.settled(other.sequence);
        assert_eq!(mock.calls.lock().unwrap().len(), 3);
        assert!(both.models[second].installed, "{both:?}");
        assert_eq!(both.active_model_id, Some(first));
        assert!(Arc::ptr_eq(&ready, &f.service.ready().unwrap()));
        assert_eq!(
            f.service
                .request_model(Action::Use, second, &both.models[second].generation)
                .unwrap_err(),
            "busy"
        );
        let removed = f.apply(Action::Remove, second, &both);
        assert!(Arc::ptr_eq(&ready, &f.service.ready().unwrap()));
        assert!(!removed.models[second].installed && removed.models[first].installed);
        mock.push(200, vec![Some("model".into())], &[]);
        let both = f.apply(Action::Download, second, &removed);
        let stopped = f.apply(Action::Stop, first, &both);
        assert!(ready.cancel.cancelled());
        assert_eq!(stopped.selected_model_id, Some(first));
        assert_eq!(
            f.service
                .request_model(Action::Remove, first, &stopped.models[first].generation)
                .unwrap_err(),
            "busy"
        );
        assert_eq!(
            f.service
                .request_model(Action::Remove, first, &stopped.models[first].generation)
                .unwrap_err(),
            "stale_generation"
        );
        fs::remove_file(f.path("started")).unwrap();
        let failed = f.activate(second, &f.status(), false);
        assert_eq!(failed.models[second].error_code, Some("start_failed"));
        assert_eq!(failed.selected_model_id, Some(first));
        assert!(f.service.ready().is_none());
        fs::remove_file(f.path("started")).unwrap();
        let switched = f.activate(second, &failed, true);
        assert_eq!(switched.active_model_id, Some(second));
        assert_eq!(switched.selected_model_id, Some(second));
        let off = f.action(Action::Off, &switched);
        assert!(off.selected_model_id.is_none() && off.active_model_id.is_none());
        assert_eq!(f.engine.epoch(), 0);
    }
}

#[test]
fn stalled_transfer_admits_capture_and_preserves_proven_bytes_across_relaunch() {
    use ModelId::S1;
    for shutdown in [true, false] {
        let mut f = Fixture::synthetic(|_| {});
        let store = f.service.fixture();
        let archive = store.mock_archive();
        let config = store.clone();
        let mock = store.transport.clone();
        mock.push(200, vec![Some("mo".into()), None], &[]);
        let start = f.dispatch(Action::Download, S1, &f.status());
        let until = Instant::now() + Duration::from_secs(3);
        while f.status().models.s1.downloaded_bytes != 2 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        let busy = f.status();
        assert_eq!(busy.generation, start.generation);
        assert_eq!(busy.models.s1.generation, start.models.s1.generation);
        drop(f.engine.admit(None).unwrap());
        if shutdown {
            f.service.close();
            f.service.wait();
        } else {
            assert_eq!(
                f.service
                    .request(Action::Cancel, &start.generation)
                    .unwrap_err(),
                "stale_generation"
            );
            f.service
                .request(Action::Cancel, start.operation_id.as_deref().unwrap())
                .unwrap();
            let partial = f.settled(start.sequence);
            assert_eq!(partial.models.s1.state, "partial");
            assert_eq!(partial.models.s1.downloaded_bytes, 2);
        }
        let (tx, events) = mpsc::channel();
        let mut service = Polish::new(f.temp.path().into(), f.engine.clone(), move |e| {
            let _ = tx.send(e);
        });
        *service.fixture() = config;
        f.service = service;
        f.events = events;
        let partial = f.status();
        assert_eq!(partial.models.s1.state, "partial", "{partial:?}");
        assert_eq!(partial.models.s1.downloaded_bytes, 2);
        if shutdown {
            let removed = f.apply(Action::Remove, S1, &partial);
            assert_eq!(removed.models.s1.state, "missing");
            assert!(!f.path("polish/partial-s1").exists());
        } else {
            mock.push(
                206,
                vec![Some("del".into())],
                &[("content-range", "bytes 2-4/5")],
            );
            mock.push(200, vec![Some(archive)], &[]);
            let installed = f.apply(Action::Download, S1, &partial);
            assert!(installed.models.s1.installed, "{installed:?}");
            assert_eq!(mock.calls.lock().unwrap()[1].1, 2);
        }
    }
}

#[test]
fn capture_or_cancel_during_verification_defers_publication_until_explicit_offline_resume() {
    for cancel in [true, false] {
        let (tx, rx) = mpsc::channel();
        let wait = Arc::new(std::sync::Barrier::new(2));
        let barrier = wait.clone();
        let once = std::sync::atomic::AtomicBool::new(false);
        let mut f = Fixture::synthetic(move |e| {
            if e.models.onivo.state == "verifying"
                && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                tx.send(()).unwrap();
                barrier.wait();
            }
        });
        let store = f.service.fixture();
        let archive = store.mock_archive();
        let mock = store.transport.clone();
        mock.push(200, vec![Some("model".into())], &[]);
        mock.push(200, vec![Some(archive)], &[]);
        let started = f.dispatch(Action::Download, ModelId::Onivo, &f.status());
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if cancel {
            f.service
                .request(Action::Cancel, started.operation_id.as_deref().unwrap())
                .unwrap();
        } else {
            drop(f.engine.admit(None).unwrap());
        }
        wait.wait();
        let interrupted = f.settled(started.sequence);
        assert_eq!(interrupted.models.onivo.state, "partial");
        assert_eq!(interrupted.state, "missing");
        assert!(interrupted.models.onivo.downloaded_bytes > 0);
        assert!(!interrupted.installed && !f.path("polish/installed").exists());
        assert_eq!(
            interrupted.models.onivo.downloaded_bytes,
            interrupted.models.onivo.total_bytes
        );
        let resuming = f.dispatch(Action::Download, ModelId::Onivo, &interrupted);
        assert_eq!(
            f.service
                .request(Action::Cancel, started.operation_id.as_deref().unwrap())
                .unwrap_err(),
            "stale_generation"
        );
        let installed = f.settled(resuming.sequence);
        assert!(installed.installed, "{installed:?}");
        assert_eq!(mock.calls.lock().unwrap().len(), 2);
    }
}

#[test]
fn interrupted_transfer_relaunch_inspects_without_truncating_then_resumes_or_removes() {
    use super::super::Cancellation;
    use ModelId::S1;
    for (checkpoint, remove) in [
        (0, false),
        (8 * 1024 * 1024, false),
        (8 * 1024 * 1024, true),
    ] {
        let mut f = Fixture::synthetic(|_| {});
        let store = f.service.fixture();
        let archive = store.mock_archive();
        let bytes = bytes::Bytes::from(vec![7; checkpoint + 3]);
        use sha2::{Digest, Sha256};
        store.model = (
            "test.gguf",
            bytes.len() as u64,
            Box::leak(format!("{:x}", Sha256::digest(&bytes)).into_boxed_str()),
        );
        let writer = store.for_model(S1);
        let mock = writer.transport.clone();
        mock.push(200, vec![Some(bytes.slice(..checkpoint + 1))], &[]);
        // Unwind at a progress tick so receive never runs its graceful final sync.
        let interrupted = std::panic::catch_unwind(|| {
            let _ = writer.download(&mut None, None, &Cancellation::default(), |_, n, _| {
                if n == checkpoint as u64 + 1 {
                    panic!("interrupted transfer");
                }
            });
        });
        assert!(interrupted.is_err());
        drop(writer);
        let path = f.path("polish/partial-s1/test.gguf");
        let partial = f.status();
        assert_eq!(partial.models.s1.state, "partial", "{partial:?}");
        assert_eq!(partial.models.s1.downloaded_bytes, checkpoint as u64);
        assert_eq!(fs::metadata(&path).unwrap().len(), checkpoint as u64 + 1);
        if remove {
            assert_eq!(
                f.apply(Action::Remove, S1, &partial).models.s1.state,
                "missing"
            );
            assert!(!path.exists());
            assert_eq!(mock.calls.lock().unwrap().len(), 1);
        } else {
            if checkpoint == 0 {
                mock.push(200, vec![Some(bytes)], &[]);
            } else {
                mock.push(
                    206,
                    vec![Some(bytes.slice(checkpoint..))],
                    &[("content-range", "bytes 8388608-8388610/8388611")],
                );
            }
            mock.push(200, vec![Some(archive)], &[]);
            let installed = f.apply(Action::Download, S1, &partial);
            assert!(installed.models.s1.installed, "{installed:?}");
            assert_eq!(mock.calls.lock().unwrap()[1].1, checkpoint as u64);
        }
    }
}

#[test]
fn hosted_use_requires_a_reaped_runner_and_never_resumes_after_local_use() {
    use super::super::Dispatch;
    use crate::providers::keys::KeyAddress::{Anthropic, GroqLegacy, OpenAi};
    use crate::services::credentials::{polish::fixture_saved, tests::CountingStore};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let mut rows = 0;
    for (id, valid) in [
        (ModelId::Onivo, false),
        (ModelId::Onivo, true),
        (ModelId::S1, false),
        (ModelId::S1, true),
    ] {
        for (model, address) in [
            (HostedModel::Gpt, GroqLegacy),
            (HostedModel::Haiku, Anthropic),
            (HostedModel::Luna, OpenAi),
        ] {
            let case = format!("{id:?}, valid {valid}, {model:?}");
            let mut f = Fixture::synthetic(|_| {});
            let installed = if id == ModelId::Onivo {
                f.setup()
            } else {
                f.download(id)
            };
            let db = Arc::new(crate::storage::test_support::initialized(&f.path("db")));
            let store = CountingStore::default();
            let credentials = CredentialService::new(store.clone());
            credentials.polish.bind(&f.service);
            let proof = fixture_saved(&credentials, &db, &f.engine, address);
            store.reset_calls();
            let sent = Arc::new(AtomicUsize::new(0));
            let count = sent.clone();
            f.service.mock_transport(Arc::new(move |_| {
                count.fetch_add(1, SeqCst);
                Box::pin(async { Err(()) })
            }));
            // Both runs of the frozen handle use this job, so only the permission differs.
            let dictate = |ready: &Arc<Ready>| {
                let job = Dispatch {
                    markers: Some(db.clone()),
                    ..Dispatch::fixture()
                };
                let next = ready.correct_for("we open the green door", vec![], Some("en"), job);
                assert!(tauri::async_runtime::block_on(next).is_none(), "{case}");
            };
            let hosted = |status: &Envelope| {
                f.service
                    .use_hosted(&credentials, &db, model, &status.generation, proof.clone())
            };
            let active = f.activate(id, &installed, true);
            assert_eq!(active.active_model_id, Some(id), "{case}");
            let pid = f.service.pid().unwrap();
            assert_eq!(hosted(&active).unwrap_err(), "busy", "{case}");
            let stopped = f.apply(Action::Stop, id, &active);
            assert_eq!(stopped.selected_model_id, Some(id), "{case}");
            let selected = hosted(&stopped).unwrap();
            f.assert_reaped(pid);
            assert!(selected.active_model_id.is_none() && selected.selected_model_id.is_none());
            assert_eq!(selected.hosted.as_ref().unwrap().model_id, model, "{case}");
            let frozen = f.service.ready().unwrap();
            dictate(&frozen);
            assert_eq!(store.read_accounts(), [address.account()], "{case}");
            assert_eq!(sent.load(SeqCst), 1, "{case}");
            store.reset_calls();
            fs::remove_file(f.path("started")).unwrap();
            let local = f.activate(id, &selected, valid);
            assert!(frozen.cancel.cancelled(), "{case}");
            let kept = valid.then_some(id);
            assert_eq!(local.selected_model_id, kept, "{case}");
            assert_eq!(local.selected, kept == Some(ModelId::Onivo), "{case}");
            let old = local.hosted.unwrap();
            assert!(!old.active, "{case}");
            let revoked = f
                .service
                .revoke_hosted(&local.generation, &old.grant_id)
                .unwrap();
            assert!(revoked.hosted.is_none(), "{case}");
            assert_eq!(revoked.selected_model_id, kept, "{case}");
            assert_eq!(f.service.ready().is_some(), valid, "{case}");
            dictate(&frozen);
            assert!(store.calls().is_empty(), "{case}");
            assert_eq!(sent.load(SeqCst), 1, "{case}");
            rows += 1;
        }
    }
    // Two local models that start or fail to start, against three hosted models.
    assert_eq!(rows, 12);
}
