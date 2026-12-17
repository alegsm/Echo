use super::*;
use reqwest::Url;
use std::{
    fs,
    sync::mpsc::{self, Receiver},
    time::Duration,
};
use tempfile::TempDir;

mod loopback;

const WAIT: Duration = Duration::from_secs(8);
pub(super) const SMALL: Model = Model {
    filename: "small.gguf",
    bytes: 3,
    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    ..MODEL
};

#[derive(Default)]
pub(super) struct Fixture {
    origin: Option<Url>,
    idle: Option<Duration>,
    pub sync_fails: bool,
    disk_full: bool,
    pub hook: Option<Box<dyn Fn(Point) -> Result<()> + Send + Sync>>,
}

impl Fixture {
    pub fn download(&self) -> Result<transport::Download> {
        let origin = self.origin.clone().ok_or(Error::Network)?;
        let mut download = transport::Download::new(self.idle.unwrap_or(WAIT))?;
        download.loopback = Some(origin);
        if self.disk_full {
            download.available = |_| Ok(0);
        }
        Ok(download)
    }
}

struct Client {
    manager: Arc<LocalModels>,
    events: Receiver<Envelope>,
    publish: Publish,
}

impl Client {
    fn new(dir: &TempDir, fixture: Fixture) -> Self {
        let (send, events) = mpsc::channel();
        let manager = Arc::new(LocalModels {
            model: SMALL,
            fixture,
            ..LocalModels::new(dir.path().into())
        });
        Self {
            manager,
            events,
            publish: Arc::new(move |event| {
                let _ = send.send(event);
            }),
        }
    }
    fn request(&self, action: Action) -> Result<Status> {
        self.manager
            .request(action, self.publish.clone())
            .map(|e| e.status)
    }
    fn read(&self) -> Status {
        self.request(Action::Read).unwrap()
    }
    fn finish(&self) -> Status {
        loop {
            let event = self.events.recv_timeout(WAIT).unwrap();
            if !matches!(
                event.status.state,
                Phase::Downloading | Phase::Verifying | Phase::Cancelling
            ) {
                return event.status;
            }
        }
    }
    fn start(&self) -> String {
        self.request(Action::Download)
            .unwrap()
            .operation_id
            .unwrap()
    }
}

fn root() -> TempDir {
    tempfile::tempdir().unwrap()
}
fn models(dir: &TempDir) -> PathBuf {
    dir.path().join("models")
}
fn part(dir: &TempDir) -> PathBuf {
    models(dir).join("small.gguf.part")
}
fn installed(dir: &TempDir) -> PathBuf {
    models(dir).join("small.gguf")
}
fn seed(dir: &TempDir, bytes: &[u8]) {
    fs::create_dir_all(models(dir)).unwrap();
    fs::write(part(dir), bytes).unwrap();
}

#[test]
fn passive_restart_verification_tamper_and_confirmed_removal() {
    let dir = root();
    let client = Client::new(&dir, Fixture::default());
    assert_eq!(client.read().state, Phase::Missing);
    assert!(!models(&dir).exists());
    seed(&dir, b"abc");
    assert_eq!(client.read().state, Phase::Partial);
    client.request(Action::Verify).unwrap();
    assert_eq!(client.finish().state, Phase::Installed);
    assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
    assert!(!part(&dir).exists());
    assert_eq!(
        client.request(Action::Download).unwrap_err(),
        Error::Conflict
    );
    let restart = Client::new(&dir, Fixture::default());
    assert_eq!(restart.read().state, Phase::PresentUnverified);
    restart.request(Action::Verify).unwrap();
    let verified = restart.finish();
    assert_eq!(verified.state, Phase::Installed);
    fs::rename(installed(&dir), models(&dir).join("saved")).unwrap();
    fs::write(installed(&dir), b"abd").unwrap();
    assert_eq!(
        restart
            .request(Action::Remove(verified.generation))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(restart.read().state, Phase::PresentUnverified);
    restart.request(Action::Verify).unwrap();
    let invalid = restart.finish();
    assert_eq!(invalid.state, Phase::Invalid);
    assert_eq!(invalid.error, Some(Error::Checksum));
    assert_eq!(
        restart
            .request(Action::Remove(invalid.generation))
            .unwrap()
            .state,
        Phase::Missing
    );
    assert!(!installed(&dir).exists());
    assert_eq!(fs::read(models(&dir).join("saved")).unwrap(), b"abc");
}

#[test]
fn changed_or_oversized_partial_requires_fresh_discard_and_never_deletes_install() {
    let dir = root();
    seed(&dir, b"a");
    let client = Client::new(&dir, Fixture::default());
    let observed = client.read();
    fs::write(part(&dir), b"excess").unwrap();
    assert_eq!(
        client
            .request(Action::Discard(observed.generation))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(client.read().state, Phase::DiscardRequired);
    fs::write(installed(&dir), b"abc").unwrap();
    assert_eq!(
        client.request(Action::Download).unwrap_err(),
        Error::Conflict
    );
    let result = client
        .request(Action::Discard(client.read().generation))
        .unwrap();
    assert_eq!(result.state, Phase::PresentUnverified);
    assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
    assert!(!part(&dir).exists());
}

#[test]
fn directories_and_hard_links_are_never_mutated() {
    for hard_link in [true, false] {
        let dir = root();
        fs::create_dir(models(&dir)).unwrap();
        let other = dir.path().join("other");
        fs::write(&other, b"keep").unwrap();
        if hard_link {
            fs::hard_link(&other, part(&dir)).unwrap();
        } else {
            fs::create_dir(part(&dir)).unwrap();
        }
        let client = Client::new(&dir, Fixture::default());
        assert_eq!(client.read().state, Phase::Unavailable);
        assert_eq!(
            client.request(Action::Download).unwrap_err(),
            Error::UnsafePath
        );
        assert_eq!(
            client
                .request(Action::Discard(client.read().generation))
                .unwrap_err(),
            Error::UnsafePath
        );
        assert!(part(&dir).exists());
        assert_eq!(fs::read(&other).unwrap(), b"keep");
    }
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_directory_or_leaf() {
    for leaf in [true, false] {
        let dir = root();
        let other = root();
        if leaf {
            fs::create_dir(models(&dir)).unwrap();
            std::os::unix::fs::symlink(other.path().join("target"), part(&dir)).unwrap();
        } else {
            std::os::unix::fs::symlink(other.path(), models(&dir)).unwrap();
        }
        let client = Client::new(&dir, Fixture::default());
        assert_eq!(client.read().error, Some(Error::UnsafePath));
        assert_eq!(
            client.request(Action::Download).unwrap_err(),
            Error::UnsafePath
        );
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}

#[test]
fn failed_sync_retains_the_complete_partial_for_offline_retry() {
    let dir = root();
    seed(&dir, b"abc");
    let client = Client::new(
        &dir,
        Fixture {
            sync_fails: true,
            ..Fixture::default()
        },
    );
    client.request(Action::Verify).unwrap();
    let status = client.finish();
    assert_eq!(status.state, Phase::Partial);
    assert_eq!(status.error, Some(Error::Filesystem));
    assert!(!installed(&dir).exists());
    let retry = Client::new(&dir, Fixture::default());
    retry.request(Action::Verify).unwrap();
    assert_eq!(retry.finish().state, Phase::Installed);
}

#[test]
fn substitutions_cannot_publish() {
    for point in [Point::Hash, Point::Publishing] {
        let dir = root();
        seed(&dir, b"abc");
        let dest = installed(&dir);
        let path = part(&dir);
        let client = Client::new(
            &dir,
            Fixture {
                hook: Some(Box::new(move |stage| {
                    if point == stage {
                        match stage {
                            Point::Hash => {
                                fs::rename(&path, path.with_extension("old"))?;
                                fs::write(&path, b"bad")?;
                            }
                            Point::Publishing => fs::write(&dest, b"existing")?,
                            _ => unreachable!(),
                        }
                    }
                    Ok(())
                })),
                ..Fixture::default()
            },
        );
        client.request(Action::Verify).unwrap();
        assert!(client.finish().error.is_some());
        if point == Point::Publishing {
            assert_eq!(fs::read(installed(&dir)).unwrap(), b"existing");
        } else {
            assert!(!installed(&dir).exists());
        }
        assert_eq!(
            fs::read(part(&dir)).unwrap(),
            if point == Point::Hash { b"bad" } else { b"abc" }
        );
    }
}

#[test]
fn admission_stays_closed_through_verification_and_publication() {
    for point in [Point::Hash, Point::BeforePublish, Point::Publishing] {
        let dir = root();
        seed(&dir, b"abc");
        let (signal, ready) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let go = Mutex::new(go);
        let client = Client::new(
            &dir,
            Fixture {
                hook: Some(Box::new(move |stage| {
                    if stage == point {
                        signal.send(()).unwrap();
                        go.lock().unwrap().recv_timeout(WAIT).unwrap();
                    }
                    Ok(())
                })),
                ..Fixture::default()
            },
        );
        let generation = client.read().generation;
        let id = client
            .request(Action::Verify)
            .unwrap()
            .operation_id
            .unwrap();
        ready.recv_timeout(WAIT).unwrap();
        for action in [
            Action::Discard(generation.clone()),
            Action::Remove(generation),
            Action::Download,
            Action::Verify,
        ] {
            assert_eq!(client.request(action).unwrap_err(), Error::Busy);
        }
        assert_eq!(
            client.request(Action::Cancel("stale".into())).unwrap_err(),
            Error::Conflict
        );
        let cancel = client.request(Action::Cancel(id));
        resume.send(()).unwrap();
        if point == Point::Publishing {
            assert_eq!(cancel.unwrap_err(), Error::Conflict);
            assert_eq!(client.finish().state, Phase::Installed);
        } else {
            assert_eq!(cancel.unwrap().state, Phase::Cancelling);
            assert_eq!(client.finish().state, Phase::Missing);
        }
        assert!(!part(&dir).exists());
    }
}

#[test]
fn installed_file_in_use_cannot_be_removed_even_with_the_active_generation() {
    let dir = root();
    fs::create_dir(models(&dir)).unwrap();
    fs::write(installed(&dir), b"abc").unwrap();
    let (signal, ready) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let go = Mutex::new(go);
    let client = Client::new(
        &dir,
        Fixture {
            hook: Some(Box::new(move |stage| {
                if stage == Point::Hash {
                    signal.send(()).unwrap();
                    go.lock().unwrap().recv_timeout(WAIT).unwrap();
                }
                Ok(())
            })),
            ..Fixture::default()
        },
    );
    let initial = client.read();
    client.request(Action::Verify).unwrap();
    ready.recv_timeout(WAIT).unwrap();
    let active = client.read();
    assert_eq!(active.state, Phase::Verifying);
    assert_eq!(active.operation_id, None);
    assert_eq!(
        client
            .request(Action::Remove(active.generation.clone()))
            .unwrap_err(),
        Error::Busy
    );
    resume.send(()).unwrap();
    assert_eq!(client.finish().state, Phase::Installed);
    for stale in [initial.generation, active.generation] {
        assert_eq!(
            client.request(Action::Remove(stale)).unwrap_err(),
            Error::Conflict
        );
    }
    assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
    // Change the same inode and byte count. Force a distinct modification time
    // even on a filesystem that rounds timestamps to a whole second.
    fs::write(installed(&dir), b"xyz").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(installed(&dir))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000))
        .unwrap();
    assert_eq!(client.read().state, Phase::PresentUnverified);
}

#[test]
fn descriptor_pin_rejects_replacement_and_same_size_writes() {
    for replace in [true, false] {
        let dir = root();
        fs::create_dir(models(&dir)).unwrap();
        fs::write(installed(&dir), b"abc").unwrap();
        let client = Client::new(&dir, Fixture::default());
        let pin = client.manager.reserve().verify(|| true).unwrap();
        assert_eq!(client.read().state, Phase::Installed);
        assert_eq!(
            client
                .request(Action::Remove(client.read().generation))
                .unwrap_err(),
            Error::Busy
        );
        if replace {
            fs::rename(installed(&dir), dir.path().join("old")).unwrap();
        }
        fs::write(installed(&dir), b"xyz").unwrap();
        assert!(pin.check().is_err());
        assert!(client.manager.reserve().verify(|| true).is_err());
        drop(pin);
        assert_eq!(
            client
                .request(Action::Remove(client.read().generation))
                .unwrap()
                .state,
            Phase::Missing
        );
    }
}
