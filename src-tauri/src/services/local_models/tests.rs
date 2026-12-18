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
    ..Q4
};

pub(super) const SMALL_Q8: Model = Model {
    filename: "small-q8.gguf",
    bytes: 4,
    sha256: "17f488f768db8fbe7a408a9469203c61e03b5fe43214b95a00e7c0c52d2fd933",
    ..Q8
};

#[derive(Default)]
pub(super) struct Fixture {
    origin: Option<Url>,
    idle: Option<Duration>,
    pub sync_fails: bool,
    available: Option<fn(&std::path::Path) -> Result<u64>>,
    pub hook: Option<Box<dyn Fn(Point) -> Result<()> + Send + Sync>>,
}

impl Fixture {
    pub fn download(&self) -> Result<transport::Download> {
        let origin = self.origin.clone().ok_or(Error::Network)?;
        let mut download = transport::Download::new(self.idle.unwrap_or(WAIT))?;
        download.loopback = Some(origin);
        if let Some(available) = self.available {
            download.available = available;
        }
        Ok(download)
    }
}

impl LocalModels {
    pub(crate) fn stalled_download(root: PathBuf, origin: Url) -> Self {
        let mut manager = Self::new(root);
        let files = Arc::get_mut(&mut manager.q8).unwrap();
        files.model = SMALL_Q8;
        files.fixture.origin = Some(origin);
        manager
    }
}

struct Client {
    id: ModelId,
    manager: Arc<LocalModels>,
    events: Receiver<Envelope>,
    publish: Publish,
}

impl Client {
    fn new(dir: &TempDir, fixture: Fixture) -> Self {
        let [q4, _] = Self::pair(dir, fixture, Fixture::default());
        q4
    }
    fn pair(dir: &TempDir, first: Fixture, second: Fixture) -> [Self; 2] {
        let mut manager = LocalModels::new(dir.path().into());
        for (slot, model, fixture) in [
            (&mut manager.q4, SMALL, first),
            (&mut manager.q8, SMALL_Q8, second),
        ] {
            let files = Arc::get_mut(slot).unwrap();
            files.model = model;
            files.fixture = fixture;
        }
        let manager = Arc::new(manager);
        [ModelId::Q4, ModelId::Q8].map(|id| {
            let (send, events) = mpsc::channel();
            Self {
                id,
                manager: manager.clone(),
                events,
                publish: Arc::new(move |event| {
                    let _ = send.send(event);
                }),
            }
        })
    }
    fn request(&self, action: Action) -> Result<Status> {
        let response = self
            .manager
            .request(self.id, action, self.publish.clone())?;
        assert_eq!(response.model_id, self.id);
        if let Some(catalog) = response.catalog {
            assert_eq!(catalog.model_id, self.id);
            assert_eq!(catalog.bytes, response.status.total_bytes);
        }
        Ok(response.status)
    }
    fn read(&self) -> Status {
        self.request(Action::Read).unwrap()
    }
    fn finish(&self) -> Status {
        loop {
            let event = self.events.recv_timeout(WAIT).unwrap();
            assert_eq!(event.model_id, self.id);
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

#[cfg(target_os = "macos")]
#[test]
fn failed_removal_consumes_confirmation_even_when_inventory_is_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let dir = root();
    let client = Client::new(&dir, Fixture::default());
    fs::create_dir(models(&dir)).unwrap();
    fs::write(installed(&dir), b"abc").unwrap();
    let generation = client.read().generation;
    let original = fs::metadata(models(&dir)).unwrap().permissions();
    fs::set_permissions(models(&dir), fs::Permissions::from_mode(0o500)).unwrap();
    let attempt = client.request(Action::Remove(generation.clone()));
    fs::set_permissions(models(&dir), original).unwrap();
    let failed = attempt.unwrap();
    assert_eq!(failed.error, Some(Error::Filesystem));
    assert_eq!(
        client.request(Action::Remove(generation)).unwrap_err(),
        Error::Conflict
    );
    assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
    assert_eq!(
        client
            .request(Action::Remove(failed.generation))
            .unwrap()
            .state,
        Phase::Missing
    );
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
    let discard = client.read().generation;
    assert_eq!(
        client.request(Action::Remove(discard.clone())).unwrap_err(),
        Error::Conflict
    );
    let result = client.request(Action::Discard(discard)).unwrap();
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
        let pin = client.manager.reserve(ModelId::Q4).verify(|| true).unwrap();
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
        assert!(client.manager.reserve(ModelId::Q4).verify(|| true).is_err());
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

#[test]
fn crossed_confirmations_tamper_and_leases_are_variant_specific() {
    let dir = root();
    let [q4, q8] = Client::pair(&dir, Fixture::default(), Fixture::default());
    seed(&dir, b"a");
    let other = models(&dir).join(SMALL_Q8.filename);
    let partial = other.with_extension("gguf.part");
    fs::write(&partial, b"w").unwrap();
    let first = q4.read().generation;
    let second = q8.read().generation;
    assert_eq!(
        q8.request(Action::Discard(first.clone())).unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        q4.request(Action::Discard(second.clone())).unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        q8.request(Action::Discard(second.clone())).unwrap().state,
        Phase::Missing
    );
    assert_eq!(q8.finish().state, Phase::Missing);
    fs::write(&partial, b"wxyz").unwrap();
    assert_eq!(
        q8.request(Action::Discard(second)).unwrap_err(),
        Error::Conflict
    );
    q8.request(Action::Verify).unwrap();
    assert_eq!(q8.finish().state, Phase::Installed);
    q4.request(Action::Discard(first)).unwrap();
    fs::write(installed(&dir), b"abc").unwrap();
    let q4_generation = q4.read().generation;
    let q8_generation = q8.read().generation;
    assert_eq!(
        q4.request(Action::Remove(q8_generation.clone()))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        q8.request(Action::Remove(q4_generation.clone()))
            .unwrap_err(),
        Error::Conflict
    );
    let pin = q8.manager.reserve(ModelId::Q8).verify(|| true).unwrap();
    assert_eq!(
        q8.request(Action::Remove(q8_generation.clone()))
            .unwrap_err(),
        Error::Busy
    );
    assert_eq!(
        q4.request(Action::Remove(q4_generation)).unwrap().state,
        Phase::Missing
    );
    pin.check().unwrap();
    fs::rename(&other, models(&dir).join("original")).unwrap();
    fs::write(&other, b"bad!").unwrap();
    assert!(pin.check().is_err());
    drop(pin);
    assert_eq!(
        q8.request(Action::Remove(q8_generation)).unwrap_err(),
        Error::Conflict
    );
    q8.request(Action::Verify).unwrap();
    assert_eq!(q8.finish().error, Some(Error::Checksum));
    assert_eq!(fs::read(other).unwrap(), b"bad!");
    assert_eq!(fs::read(models(&dir).join("original")).unwrap(), b"wxyz");
}
