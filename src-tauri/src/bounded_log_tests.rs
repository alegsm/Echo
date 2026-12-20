use super::*;

#[test]
fn repeated_rotations_keep_active_and_two_archives() {
    let directory = test_directory("rotation");
    let mut writer = BoundedLogWriter::open(directory.clone(), 48).unwrap();
    for index in 0..12 {
        writeln!(writer, "record-{index:02}-with-content").unwrap();
        writer.flush().unwrap();
    }
    let mut names = file_names(&directory);
    names.sort();
    assert_eq!(names, ["Echo.1.log", "Echo.2.log", "Echo.log"]);
    assert!(total_bytes(&directory) <= 144);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn oversized_writes_are_bounded_and_report_consumed() {
    let directory = test_directory("line-bound");
    let mut writer = BoundedLogWriter::open(directory.clone(), 1_000_000).unwrap();
    let input = vec![b'x'; MAX_WRITE_BYTES * 2];
    assert_eq!(writer.write(&input).unwrap(), input.len());
    writer.write_all(b"\n").unwrap();
    writer.flush().unwrap();
    let content = fs::read(directory.join(ACTIVE_NAME)).unwrap();
    assert!(content.len() <= MAX_WRITE_BYTES);
    assert!(content.ends_with(TRUNCATED_SUFFIX));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn fragmented_record_stays_in_one_file() {
    let directory = test_directory("fragments");
    let mut writer = BoundedLogWriter::open(directory.clone(), 32).unwrap();
    writer.write_all(b"first-line\n").unwrap();
    writer.write_all(b"second").unwrap();
    writer.write_all(b"-line").unwrap();
    writer.write_all(b"\n").unwrap();
    writer.flush().unwrap();
    assert_eq!(
        payload(&fs::read_to_string(directory.join(ACTIVE_NAME)).unwrap()),
        "second-line\n"
    );
    assert_eq!(
        payload(&fs::read_to_string(directory.join(ARCHIVE_NAMES[0])).unwrap()),
        "first-line\n"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn serialized_concurrent_flood_keeps_complete_records_and_three_files() {
    use std::sync::{Arc, Mutex};

    let directory = test_directory("concurrent");
    let writer = Arc::new(Mutex::new(
        BoundedLogWriter::open(directory.clone(), 256).unwrap(),
    ));
    let handles: Vec<_> = (0..4)
        .map(|thread| {
            let writer = Arc::clone(&writer);
            std::thread::spawn(move || {
                for record in 0..20 {
                    writeln!(
                        writer.lock().unwrap(),
                        "thread={thread};record={record};payload=complete"
                    )
                    .unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    writer.lock().unwrap().flush().unwrap();
    assert!(file_names(&directory).len() <= 3);
    for name in file_names(&directory) {
        let content = fs::read_to_string(directory.join(name)).unwrap();
        assert!(content
            .lines()
            .all(|line| line.ends_with("payload=complete")));
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn fern_dispatch_writes_through_the_bounded_sink() {
    let directory = test_directory("fern");
    let (_, logger) = dispatch(directory.clone())
        .unwrap()
        .format(|out, message, _record| out.finish(format_args!("formatted:{message}")))
        .into_log();
    let record = log::Record::builder()
        .level(log::Level::Info)
        .target("echo")
        .args(format_args!("diagnostic-event"))
        .build();
    logger.log(&record);
    logger.flush();
    assert_eq!(
        payload(&fs::read_to_string(directory.join(ACTIVE_NAME)).unwrap()),
        "formatted:diagnostic-event\n"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn rotation_does_not_touch_unowned_files() {
    let directory = test_directory("ownership");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("Other.log"), b"keep").unwrap();
    fs::write(directory.join("Echo_notes.txt"), b"keep").unwrap();
    for name in [
        "Echo_legacy.log.bak",
        "Echo_notes.log",
        "Echo_notes.log.bak",
        "Echo_2026-02-29_22-30-00.log",
        "Echo_2024-02-29_24-00-00.log",
        ".echo-log-normalize-other",
    ] {
        fs::write(directory.join(name), b"keep").unwrap();
    }
    let _writer = BoundedLogWriter::open(directory.clone(), 48).unwrap();
    assert!(directory.join("Other.log").exists());
    assert!(directory.join("Echo_notes.txt").exists());
    assert_eq!(file_names(&directory).len(), 9);
    for name in file_names(&directory) {
        if name != ACTIVE_NAME {
            assert_eq!(fs::read(directory.join(name)).unwrap(), b"keep");
        }
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn startup_bounds_all_owned_files_at_complete_record_boundaries() {
    let directory = test_directory("startup-bound");
    fs::create_dir_all(&directory).unwrap();
    for name in [ACTIVE_NAME, ARCHIVE_NAMES[0], ARCHIVE_NAMES[1]] {
        fs::write(directory.join(name), repeated_records(12)).unwrap();
    }
    let _writer = BoundedLogWriter::open(directory.clone(), 40).unwrap();
    for name in [ACTIVE_NAME, ARCHIVE_NAMES[0], ARCHIVE_NAMES[1]] {
        let content = fs::read_to_string(directory.join(name)).unwrap();
        assert!(content.len() <= 40);
        assert!(!content.is_empty());
        assert!(content
            .lines()
            .all(|line| payload(line).starts_with("record=")));
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn startup_preserves_small_existing_logs_byte_for_byte() {
    let directory = test_directory("startup-preserve");
    fs::create_dir_all(&directory).unwrap();
    let original = repeated_records(2);
    fs::write(directory.join(ACTIVE_NAME), &original).unwrap();
    let _writer = BoundedLogWriter::open(directory.clone(), 328).unwrap();
    assert_eq!(fs::read(directory.join(ACTIVE_NAME)).unwrap(), original);
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn directory_and_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let directory = test_directory("permissions");
    let mut writer = BoundedLogWriter::open(directory.clone(), 48).unwrap();
    writer.write_all(b"content").unwrap();
    writer.flush().unwrap();
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(directory.join(ACTIVE_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    fs::remove_dir_all(directory).unwrap();
}

fn test_directory(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("echo-log-{label}-{}", uuid::Uuid::new_v4()))
}

fn file_names(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn total_bytes(directory: &Path) -> u64 {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum()
}

fn repeated_records(count: usize) -> Vec<u8> {
    (0..count)
        .flat_map(|index| format!("[{}] record={index:02}\n", now_ms().unwrap()).into_bytes())
        .collect()
}

#[test]
fn startup_discards_undatable_expired_and_incomplete_records() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join(ACTIVE_NAME);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let fresh = format!("[{now}] fresh\n");
    fs::write(
        &log,
        format!("[1] expired\nunknown\n{fresh}[{now}] incomplete"),
    )
    .unwrap();
    let (_, logger) = dispatch(dir.path().to_owned()).unwrap().into_log();
    logger.flush();
    assert_eq!(fs::read_to_string(log).unwrap(), fresh);
}

#[test]
fn deadlines_cover_legacy_reopen_continuous_writes_idle_and_rollback() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(ACTIVE_NAME);
    let cutoff = 1_704_067_200_000_u64; // 2024-01-01 UTC
    let now = cutoff + RETENTION;
    let time = Arc::new(AtomicU64::new(now));
    let clock = time.clone();
    let (writer, control) = BoundedLogWriter::deferred(
        dir.path().into(),
        MAX_FILE_BYTES,
        Box::new(move || Ok(clock.load(SeqCst))),
    );
    assert!(!path.exists());
    fs::write(
        &path,
        format!(
            "[{}] older\n[{cutoff}] expired\n[{}] fresh\n[{}] future\n",
            cutoff - 1,
            cutoff + 1,
            now + 1
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join(ARCHIVE_NAMES[1]),
        "[2024-01-01][00:00:00][a][WARN] old\n[2024-02-30][00:00:00][a][INFO] invalid\n",
    )
    .unwrap();
    for ext in ["log", "log.bak"] {
        fs::write(
            dir.path().join(format!("Echo_2024-01-03_10-00-20.{ext}")),
            format!("[2024-01-01][00:00:02][echo][ERROR] kept-{ext}\n"),
        )
        .unwrap();
    }
    let stale = dir
        .path()
        .join(format!(".echo-log-normalize-{}", uuid::Uuid::new_v4()));
    fs::write(&stale, b"stale").unwrap();
    control.start();
    let (_, logger) = writer.dispatch().into_log();
    let emit = || {
        logger.log(
            &log::Record::builder()
                .level(log::Level::Warn)
                .args(format_args!("warning"))
                .build(),
        )
    };
    let first = fs::read_to_string(&path).unwrap();
    assert_eq!(first.lines().count(), 3);
    assert!(
        first.contains("fresh") && first.contains("kept-log\n") && first.contains("kept-log.bak")
    );
    assert_eq!(file_names(dir.path()), [ACTIVE_NAME]);
    emit();
    time.store(now + 1, SeqCst);
    emit();
    let second = fs::read_to_string(&path).unwrap();
    assert!(!second.contains("fresh"));
    assert_eq!(second.matches("warning").count(), 2);
    time.store(now + RETENTION, SeqCst);
    control.wake();
    let until = std::time::Instant::now() + Duration::from_secs(3);
    while fs::read_to_string(&path).unwrap() != format!("[{}] warning\n", now + 1) {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    time.store(now, SeqCst);
    emit();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("[{now}] warning\n")
    );
    control.stop();
    drop(logger);
    time.store(now + RETENTION, SeqCst);
    let (writer, control) = BoundedLogWriter::deferred(
        dir.path().into(),
        MAX_FILE_BYTES,
        Box::new(move || Ok(time.load(SeqCst))),
    );
    control.start();
    assert_eq!(fs::read(&path).unwrap(), b"");
    drop(writer);
    assert!(control.stopped());
}

#[cfg(unix)]
#[test]
fn unsafe_directory_files_and_replaced_handles_are_refused() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("untouched");
    fs::write(&outside, b"keep").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
    let linked = dir.path().join("linked");
    symlink(dir.path(), &linked).unwrap();
    assert!(BoundedLogWriter::open(linked, 128).is_err());
    for (i, name) in [
        ACTIVE_NAME,
        ARCHIVE_NAMES[0],
        "Echo_2024-01-01_00-00-00.log",
        ".echo-log-normalize-406245e0-3412-4e8a-83ce-142f669b00fb",
    ]
    .iter()
    .enumerate()
    {
        let root = dir.path().join(i.to_string());
        fs::create_dir(&root).unwrap();
        symlink(&outside, root.join(name)).unwrap();
        assert!(BoundedLogWriter::open(root.clone(), 128).is_err());
        fs::remove_file(root.join(name)).unwrap();
        fs::hard_link(&outside, root.join(name)).unwrap();
        assert!(BoundedLogWriter::open(root, 128).is_err());
    }
    let root = dir.path().join("logs");
    let mut writer = BoundedLogWriter::open(root.clone(), 128).unwrap();
    let old = root.join("old");
    fs::rename(root.join(ACTIVE_NAME), &old).unwrap();
    symlink(&outside, root.join(ACTIVE_NAME)).unwrap();
    assert!(writeln!(writer, "blocked").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    assert_eq!(
        fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o644
    );
    fs::remove_file(root.join(ACTIVE_NAME)).unwrap();
    writeln!(writer, "recovered").unwrap();
    assert_eq!(fs::read(old).unwrap(), b"");
    assert_eq!(
        payload(&fs::read_to_string(root.join(ACTIVE_NAME)).unwrap()),
        "recovered\n"
    );
}

#[test]
fn real_dispatch_keeps_three_mib_of_newest_whole_lines() {
    let dir = tempfile::tempdir().unwrap();
    let (_, logger) = dispatch(dir.path().into()).unwrap().into_log();
    let data = "x".repeat(MAX_WRITE_BYTES);
    for index in 0..64 {
        logger.log(
            &log::Record::builder()
                .level(log::Level::Error)
                .args(format_args!("event={index} {data}"))
                .build(),
        );
    }
    logger.flush();
    assert_eq!(total_bytes(dir.path()), 3 * MAX_FILE_BYTES);
    let mut indices = 16..64;
    for name in NAMES.iter().rev() {
        let content = fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(content.len(), MAX_FILE_BYTES as usize);
        for line in content.split_inclusive('\n') {
            assert_eq!(line.len(), MAX_WRITE_BYTES);
            assert!(line.as_bytes().ends_with(TRUNCATED_SUFFIX));
            assert!(payload(line).starts_with(&format!("event={} ", indices.next().unwrap())));
        }
    }
    assert_eq!(indices.next(), None);
}

#[cfg(unix)]
#[test]
fn probe_and_start_refuse_denied_or_linked_entries_without_changing_them() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join(ACTIVE_NAME);
    let outside = dir.path().join("other");
    fs::write(&outside, b"preserve").unwrap();
    symlink(&outside, &active).unwrap();
    assert!(probe(&Location::new(dir.path().into()), ".probe").is_err());
    assert!(!exists(&Location::new(dir.path().into())));
    assert_eq!(fs::read(&outside).unwrap(), b"preserve");
    fs::remove_file(&active).unwrap();
    fs::write(&active, b"unreadable").unwrap();
    fs::set_permissions(&active, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged test runner can still open mode-000 files.
    if fs::File::open(&active).is_err() {
        assert!(probe(&Location::new(dir.path().into()), ".probe").is_err());
        assert!(BoundedLogWriter::open(dir.path().into(), MAX_FILE_BYTES).is_err());
        fs::set_permissions(&active, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(active).unwrap(), b"unreadable");
    }
}

#[test]
fn shutdown_does_not_wait_for_blocked_maintenance() {
    let dir = tempfile::tempdir().unwrap();
    let (started, waiting) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let paused = Mutex::new(paused);
    let block = Arc::new(AtomicBool::new(false));
    let stall = block.clone();
    let (writer, control) = BoundedLogWriter::deferred(
        dir.path().into(),
        MAX_FILE_BYTES,
        Box::new(move || {
            if stall.load(Ordering::Acquire) {
                started.send(()).unwrap();
                let _ = paused.lock().unwrap().recv_timeout(Duration::from_secs(3));
            }
            now_ms()
        }),
    );
    control.start();
    block.store(true, Ordering::Release);
    control.wake();
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    let before = std::time::Instant::now();
    control.stop();
    drop(writer);
    assert!(before.elapsed() < Duration::from_secs(1));
    resume.send(()).unwrap();
}

#[cfg(unix)]
#[test]
fn linked_profile_resolves_once_but_echo_components_cannot_redirect_writes() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let actual = root.path().join("actual");
    let other = root.path().join("other");
    fs::create_dir(&actual).unwrap();
    fs::create_dir(&other).unwrap();
    symlink(&actual, &profile).unwrap();
    let path = profile.join("missing/base/app.echostt.desktop/logs");
    let mut writer = BoundedLogWriter::open(path.clone(), 128).unwrap();
    assert!(exists(writer.control.directory()));
    probe(writer.control.directory(), ".probe").unwrap();
    fs::remove_file(&profile).unwrap();
    symlink(&other, &profile).unwrap();
    writeln!(writer, "pinned").unwrap();
    assert!(exists(writer.control.directory()));
    probe(writer.control.directory(), ".probe").unwrap();
    assert!(!other.join("missing").exists());
    let identifier = actual.join("missing/base/app.echostt.desktop");
    assert!(fs::read_to_string(identifier.join("logs/Echo.log"))
        .unwrap()
        .contains("pinned"));
    fs::rename(&identifier, actual.join("old")).unwrap();
    symlink(&other, &identifier).unwrap();
    assert!(writeln!(writer, "redirected").is_err());
    let redirected = identifier.join("logs");
    assert!(!exists(&Location::new(redirected.clone())));
    assert!(probe(&Location::new(redirected.clone()), ".probe").is_err());
    assert!(BoundedLogWriter::open(redirected, 128).is_err());
    assert!(file_names(&other).is_empty());
}

#[cfg(unix)]
#[test]
fn checking_existence_neither_creates_nor_changes_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    assert!(!exists(&Location::new(missing.clone())));
    assert!(!missing.exists());
    fs::create_dir(&missing).unwrap();
    fs::write(missing.join(ACTIVE_NAME), b"").unwrap();
    fs::set_permissions(&missing, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(exists(&Location::new(missing.clone())));
    assert_eq!(
        fs::metadata(&missing).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn dense_expiries_bound_replacements_and_keep_fresh_records() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let start = 1_704_067_200_000_u64;
    let now = start + RETENTION;
    let time = Arc::new(AtomicU64::new(now - 1));
    let clock = time.clone();
    let (mut writer, control) = BoundedLogWriter::deferred(
        dir.path().into(),
        MAX_FILE_BYTES,
        Box::new(move || Ok(clock.load(SeqCst))),
    );
    let archive = dir.path().join(ARCHIVE_NAMES[0]);
    let active = dir.path().join(ACTIVE_NAME);
    let burst: String = (0..240)
        .map(|i| format!("[{}] burst\n", start + i * 500))
        .collect();
    fs::write(&archive, format!("{burst}[{}] survives\n", now - 2)).unwrap();
    let fresh = format!("[{}] {}\n", now - 1, "x".repeat(MAX_WRITE_BYTES - 17));
    assert_eq!(fresh.len(), MAX_WRITE_BYTES);
    fs::write(&active, fresh.repeat(16)).unwrap();
    control.start();
    let file_id = |path: &Path| identity(&fs::File::open(path).unwrap()).unwrap();
    let original = file_id(&active);
    let mut previous = file_id(&archive);
    let mut replacements = 0;
    for i in 0..240 {
        time.store(now + i * 500, SeqCst);
        control.delay();
        if i == 0 {
            let kept = fs::read_to_string(&archive).unwrap();
            assert_eq!(kept.matches("burst").count(), 119);
            assert!(kept.starts_with(&format!("[{}] burst", start + 60_500)));
        }
        let next = file_id(&archive);
        replacements += usize::from(next != previous);
        previous = next;
    }
    assert!(replacements <= 2, "{replacements} replacements");
    assert_eq!(original, file_id(&active));
    assert_eq!(
        fs::read_to_string(archive).unwrap(),
        format!("[{}] survives\n", now - 2)
    );
    writeln!(writer, "after burst").unwrap();
    assert!(fs::read_to_string(active)
        .unwrap()
        .ends_with("after burst\n"));
    assert!(total_bytes(dir.path()) <= 3 * MAX_FILE_BYTES);
}

#[cfg(target_os = "macos")]
#[test]
fn locked_legacy_and_scratch_do_not_block_append_or_duplicate_on_retry() {
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("Echo_2024-01-01_00-00-00.log");
    let scratch = dir
        .path()
        .join(format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4()));
    let fresh = format!("[{}] legacy\n", now_ms().unwrap());
    fs::write(&legacy, fresh.repeat(2)).unwrap();
    fs::write(&scratch, "scratch").unwrap();
    let handles = [&legacy, &scratch].map(|path| fs::File::open(path).unwrap());
    let flags = |value| {
        for file in &handles {
            // SAFETY: these are open handles to private synthetic test files.
            assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), value) }, 0);
        }
    };
    flags(libc::UF_IMMUTABLE);
    let first = BoundedLogWriter::open(dir.path().into(), 512)
        .and_then(|mut writer| writeln!(writer, "ordinary"));
    flags(0);
    let mut writer = BoundedLogWriter::open(dir.path().into(), 512).unwrap();
    writeln!(writer, "again").unwrap();
    first.unwrap();
    let contents = fs::read_to_string(dir.path().join(ACTIVE_NAME)).unwrap();
    assert_eq!(contents.matches("legacy").count(), 2);
    assert!(contents.contains("ordinary") && contents.contains("again"));
    assert_eq!(file_names(dir.path()), [ACTIVE_NAME]);
}
