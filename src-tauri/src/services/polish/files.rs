//! Only the app-data ancestors are trusted. Every subsequent lookup is one
//! basename relative to an already opened directory. Never follow import links.
use super::manifest::{Entry, ModelId, ARCHIVE, MODEL, RUNTIME};
#[path = "archive.rs"]
mod archive;
#[path = "download.rs"]
pub(super) mod download;
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub(super) type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "invalid_files";
const CHANGED: &str = "installation_changed";
const IO: &str = "io_failed";
const RECEIPT: &str = "echo-install.json";

fn name(value: &str) -> CString {
    // Callers use only constants and generated UUIDs.
    assert!(!value.contains('/') && value != "." && value != "..");
    CString::new(value).unwrap()
}

fn open(parent: &File, leaf: &str, flags: i32, mode: i32) -> io::Result<File> {
    // SAFETY: The directory and NUL-terminated name live through openat. The mode is promoted for varargs.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name(leaf).as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW,
            mode,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: openat returned a new descriptor and this File takes sole ownership.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn dir(parent: &File, leaf: &str) -> io::Result<File> {
    open(parent, leaf, libc::O_DIRECTORY, 0)
}
fn base(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(INVALID);
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
        .open(path)
        .map_err(|_| INVALID)
}
fn optional(parent: &File, leaf: &str) -> Result<Option<File>> {
    match dir(parent, leaf) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(INVALID),
    }
}

// The directory stream owns a separate open description and offset.
fn inventory(parent: &File, names: impl IntoIterator<Item = &'static str>) -> Result<()> {
    let mut expected: std::collections::BTreeSet<_> =
        names.into_iter().map(str::as_bytes).collect();
    use std::os::fd::IntoRawFd;
    let file = dir_current(parent)?;
    // SAFETY: The descriptor stays live until fdopendir succeeds and takes ownership.
    let stream = unsafe { libc::fdopendir(file.as_raw_fd()) };
    if stream.is_null() {
        return Err(IO);
    }
    let _ = file.into_raw_fd();
    // SAFETY: The stream is exclusively owned. Read each NUL-terminated name before the next call.
    let result = unsafe {
        loop {
            *libc::__error() = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break if *libc::__error() == 0 && expected.is_empty() {
                    Ok(())
                } else {
                    Err(INVALID)
                };
            }
            let basename = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if !matches!(basename, b"." | b"..") && !expected.remove(basename) {
                break Err(INVALID);
            }
        }
    };
    // SAFETY: This is the sole close of the stream and its descriptor.
    unsafe {
        libc::closedir(stream);
    }
    result
}

fn dir_current(parent: &File) -> Result<File> {
    // SAFETY: The directory and static name are valid throughout the call.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c".".as_ptr(),
            libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(IO)
    } else {
        // SAFETY: The successful openat returned a fresh descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn rename(parent: &File, old: &str, new: &str) -> Result<()> {
    let fd = parent.as_raw_fd();
    // SAFETY: Both names and the open parent remain valid through the exclusive rename.
    let r = unsafe {
        libc::renameatx_np(
            fd,
            name(old).as_ptr(),
            fd,
            name(new).as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    (r == 0).then_some(()).ok_or(CHANGED)
}

fn uid() -> u32 {
    // SAFETY: geteuid takes no pointers or handles.
    unsafe { libc::geteuid() }
}

type Id = (u64, u64);
fn id(file: &File) -> Result<Id> {
    let m = file.metadata().map_err(|_| IO)?;
    Ok((m.dev(), m.ino()))
}
fn entry_id(dir: &File, leaf: &str) -> Result<Id> {
    Ok(stamp(dir, leaf)?.0)
}
type Stamp = (Id, i64, i64);
fn stamp(dir: &File, leaf: &str) -> Result<Stamp> {
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: The directory and name are live and the output points to a full stat.
    let result = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name(leaf).as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(INVALID);
    }
    // SAFETY: A successful fstatat initialized the entire result.
    let stat = unsafe { stat.assume_init() };
    if stat.st_uid != uid()
        || stat.st_nlink != 1
        || !matches!(stat.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFLNK)
    {
        return Err(INVALID);
    }
    Ok((
        (stat.st_dev as u64, stat.st_ino),
        stat.st_ctime,
        stat.st_ctime_nsec,
    ))
}
fn regular(dir: &File, leaf: &str) -> Result<File> {
    let file = open(dir, leaf, libc::O_RDONLY, 0).map_err(|_| INVALID)?;
    let meta = file.metadata().map_err(|_| IO)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(INVALID);
    }
    Ok(file)
}
fn alias(dir: &File, leaf: &str, target: &str) -> Result<()> {
    let mut buf = [0u8; 256];
    // SAFETY: The open directory, name and writable buffer of exactly buf.len() bytes are live.
    let n = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name(leaf).as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 || &buf[..n as usize] != target.as_bytes() {
        return Err(INVALID);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Contents {
    root: Id,
    directory: Id,
    entries: Vec<Id>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Identity {
    contents: Contents,
    receipt: Stamp,
    stamps: Vec<Stamp>,
}

#[derive(Clone)]
pub(super) struct Store {
    pub key: ModelId,
    pub archive: Entry,
    #[cfg(test)]
    pub transport: download::Mock,
    pub root: PathBuf,
    pub scratch: PathBuf,
    pub model: Entry,
    pub runtime: &'static [Entry],
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            key: ModelId::Onivo,
            archive: ARCHIVE,
            #[cfg(test)]
            transport: Default::default(),
            root,
            scratch: PathBuf::from("/private/tmp"),
            model: MODEL,
            runtime: RUNTIME,
        }
    }
    pub fn for_model(&self, key: ModelId) -> Self {
        let mut next = self.clone();
        next.key = key;
        next.model = key.model();
        #[cfg(test)]
        if self.model.0 == "test.gguf" {
            next.model = self.model;
        }
        next
    }
    fn entries(&self) -> impl Iterator<Item = Entry> + '_ {
        std::iter::once(self.model).chain(self.runtime.iter().copied())
    }
    fn parent(&self) -> Result<Option<File>> {
        let parent = optional(&base(&self.root)?, "polish")?;
        if let Some(folder) = &parent {
            let meta = folder.metadata().map_err(|_| IO)?;
            // Legacy imports can live in a non-private but non-writable parent.
            if meta.uid() != uid() || meta.mode() & 0o022 != 0 {
                return Err(INVALID);
            }
        }
        Ok(parent)
    }
    fn identify(&self, parent: &File, folder: &File) -> Result<Contents> {
        let meta = folder.metadata().map_err(|_| IO)?;
        if meta.mode() & 0o077 != 0 || meta.uid() != uid() {
            return Err(INVALID);
        }
        Ok(Contents {
            root: id(parent)?,
            directory: id(folder)?,
            entries: self
                .entries()
                .map(|(leaf, _, _)| entry_id(folder, leaf))
                .collect::<Result<_>>()?,
        })
    }

    fn proof(&self, parent: &File, folder: &File) -> Result<Identity> {
        inventory(folder, self.entries().map(|e| e.0).chain([RECEIPT]))?;
        let contents = self.identify(parent, folder)?;
        let before = stamp(folder, RECEIPT)?;
        let receipt = regular(folder, RECEIPT)?;
        if id(&receipt)? != before.0 {
            return Err(CHANGED);
        }
        if receipt.metadata().map_err(|_| IO)?.len() > 4096
            || serde_json::from_reader::<_, Contents>(receipt.take(4097)).map_err(|_| INVALID)?
                != contents
        {
            return Err(CHANGED);
        }
        Ok(Identity {
            contents,
            receipt: before,
            stamps: self
                .entries()
                .map(|e| stamp(folder, e.0))
                .collect::<Result<_>>()?,
        })
    }

    pub fn inspect(&self, live: &dyn Fn() -> bool) -> Result<Option<Identity>> {
        self.cached(None, live)
    }
    pub fn cached(
        &self,
        cached: Option<&Identity>,
        live: &dyn Fn() -> bool,
    ) -> Result<Option<Identity>> {
        let Some(parent) = self.parent()? else {
            return Ok(None);
        };
        let Some(folder) = optional(&parent, self.key.install())? else {
            return Ok(None);
        };
        let proof = self.proof(&parent, &folder)?;
        if cached == Some(&proof) {
            return Ok(Some(proof));
        }
        for entry in self.entries() {
            transfer(&folder, entry, None, live, &mut |_| {})?;
        }
        self.check(&proof)?;
        Ok(Some(proof))
    }

    pub fn check(&self, expected: &Identity) -> Result<File> {
        let parent = self.parent()?.ok_or(CHANGED)?;
        let folder = dir(&parent, self.key.install()).map_err(|_| CHANGED)?;
        if self.proof(&parent, &folder)? != *expected {
            return Err(CHANGED);
        }
        Ok(folder)
    }

    pub fn stage(
        &self,
        live: &dyn Fn() -> bool,
        mut progress: impl FnMut(u8),
    ) -> Result<(Stage, Identity)> {
        let parent = self.parent()?.ok_or("import_missing")?;
        if optional(&parent, self.key.install())?.is_some() {
            return Err(CHANGED);
        }
        let import = optional(&parent, "import")?.ok_or("import_missing")?;
        inventory(&import, [self.model.0, "b13171"])?;
        let runtime = dir(&import, "b13171").map_err(|_| INVALID)?;
        inventory(&runtime, self.runtime.iter().map(|e| e.0))?;
        let mut stage = Stage::new(parent)?;
        let total = self.entries().map(|e| e.1).sum::<u64>();
        let mut copied = 0;
        let mut report = |n| {
            copied += n;
            progress((copied * 100u64 / total) as u8);
        };
        transfer(&import, self.model, Some(&mut stage), live, &mut report)?;
        for &entry in self.runtime {
            transfer(&runtime, entry, Some(&mut stage), live, &mut report)?;
        }
        inventory(&import, [self.model.0, "b13171"])?;
        inventory(&runtime, self.runtime.iter().map(|e| e.0))?;
        if id(&dir(&stage.parent, "import").map_err(|_| CHANGED)?)? != id(&import)?
            || id(&dir(&import, "b13171").map_err(|_| CHANGED)?)? != id(&runtime)?
        {
            return Err(CHANGED);
        }
        self.seal(stage, live)
    }

    fn seal(&self, mut stage: Stage, live: &dyn Fn() -> bool) -> Result<(Stage, Identity)> {
        stage.check_entries()?;
        let contents = self.identify(&stage.parent, &stage.folder)?;
        let receipt = stage.create(RECEIPT)?;
        serde_json::to_writer(&receipt, &contents).map_err(|_| IO)?;
        receipt.sync_all().map_err(|_| IO)?;
        let proof = self.proof(&stage.parent, &stage.folder)?;
        stage.check_entries()?;
        self.verify_copy(&mut stage, live)?;
        Ok((stage, proof))
    }

    fn verify_copy(&self, stage: &mut Stage, live: &dyn Fn() -> bool) -> Result<()> {
        stage.freeze()?;
        for entry in self.entries() {
            transfer(&stage.folder, entry, None, live, &mut |_| {})?;
        }
        stage.check_entries()
    }

    // Execute only private copies. A change to the installation after validation
    // cannot substitute a binary, weight or library on the launch path.
    pub fn execution(&self, proof: &Identity, live: &dyn Fn() -> bool) -> Result<Stage> {
        let source = self.check(proof)?;
        let mut stage = Stage::new(base(&self.scratch)?)?;
        for entry in self.entries() {
            transfer(&source, entry, Some(&mut stage), live, &mut |_| {})?;
        }
        self.verify_copy(&mut stage, live)?;
        self.check(proof)?;
        Ok(stage)
    }

    pub fn isolate(&self, proof: &Identity) -> Result<Stage> {
        let parent = self.parent()?.ok_or(CHANGED)?;
        let folder = self.check(proof)?;
        self.isolate_verified(parent, folder, self.key.install(), proof)
    }

    fn isolate_verified(
        &self,
        parent: File,
        folder: File,
        source: &str,
        proof: &Identity,
    ) -> Result<Stage> {
        if id(&parent)? != proof.contents.root || id(&folder)? != proof.contents.directory {
            return Err(CHANGED);
        }
        let leaf = uuid::Uuid::new_v4().to_string();
        rename(&parent, source, &leaf)?;
        let mut stage = Stage {
            parent,
            folder,
            leaf,
            frozen: Vec::new(),
            owned: Vec::new(),
            keep: true,
        };
        if !stage.bound() || self.proof(&stage.parent, &stage.folder).as_ref() != Ok(proof) {
            let _ = rename(&stage.parent, &stage.leaf, source);
            return Err(CHANGED);
        }
        stage.owned = self
            .entries()
            .map(|e| e.0)
            .zip(proof.contents.entries.iter().copied())
            .collect();
        stage.owned.push((RECEIPT, proof.receipt.0));
        stage.frozen = proof.stamps.clone();
        stage.frozen.push(proof.receipt);
        Ok(stage)
    }
}

fn transfer(
    source: &File,
    (leaf, size, pin): Entry,
    mut stage: Option<&mut Stage>,
    live: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<()> {
    if !live() {
        return Err("busy");
    }
    let before = stamp(source, leaf)?;
    if size == 0 {
        alias(source, leaf, pin)?;
        if let Some(dest) = stage {
            dest.link(leaf, pin)?;
        }
    } else {
        let mut file = regular(source, leaf)?;
        if id(&file)? != before.0 || file.metadata().map_err(|_| IO)?.len() != size {
            return Err(INVALID);
        }
        let mut out = stage.as_mut().map(|dest| dest.create(leaf)).transpose()?;
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut left = size;
        while left > 0 {
            if !live() {
                return Err("busy");
            }
            let n = buf.len().min(left as usize);
            file.read_exact(&mut buf[..n]).map_err(|_| INVALID)?;
            hash.update(&buf[..n]);
            if let Some(target) = &mut out {
                target.write_all(&buf[..n]).map_err(|_| IO)?;
            }
            left -= n as u64;
            progress(n as u64);
        }
        if let Some(target) = out {
            target.sync_all().map_err(|_| IO)?;
        }
        if file.metadata().map_err(|_| IO)?.len() != size || format!("{:x}", hash.finalize()) != pin
        {
            return Err(INVALID);
        }
    }
    if before != stamp(source, leaf)? {
        return Err(CHANGED);
    }
    Ok(())
}

pub(super) struct Stage {
    parent: File,
    folder: File,
    pub leaf: String,
    frozen: Vec<Stamp>,
    owned: Vec<(&'static str, Id)>,
    keep: bool,
}
impl Stage {
    fn new(parent: File) -> Result<Self> {
        let leaf = uuid::Uuid::new_v4().to_string();
        // SAFETY: The parent and generated basename are live for mkdirat.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name(&leaf).as_ptr(), 0o700) } != 0 {
            return Err(IO);
        }
        let folder = dir(&parent, &leaf).map_err(|_| IO)?;
        Ok(Self {
            parent,
            folder,
            leaf,
            frozen: Vec::new(),
            owned: Vec::new(),
            keep: false,
        })
    }
    fn link(&mut self, leaf: &'static str, pin: &str) -> Result<()> {
        // SAFETY: Both names and the destination descriptor stay live through symlinkat.
        if unsafe {
            libc::symlinkat(
                name(pin).as_ptr(),
                self.folder.as_raw_fd(),
                name(leaf).as_ptr(),
            )
        } != 0
        {
            return Err(IO);
        }
        self.owned.push((leaf, entry_id(&self.folder, leaf)?));
        Ok(())
    }
    fn create(&mut self, leaf: &'static str) -> Result<File> {
        let mode = if leaf == "llama-server" { 0o700 } else { 0o600 };
        let file = open(
            &self.folder,
            leaf,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            mode,
        )
        .map_err(|_| IO)?;
        self.owned.push((leaf, id(&file)?));
        Ok(file)
    }
    pub fn bound(&self) -> bool {
        dir(&self.parent, &self.leaf)
            .is_ok_and(|file| id(&file).is_ok_and(|i| id(&self.folder) == Ok(i)))
    }
    pub fn publish(&mut self, destination: &str) -> Result<()> {
        self.check_entries()?;
        rename(&self.parent, &self.leaf, destination)?;
        self.leaf = destination.into();
        Ok(())
    }
    pub fn retain(&mut self) {
        self.keep = true;
    }
    fn freeze(&mut self) -> Result<()> {
        self.frozen = self
            .owned
            .iter()
            .map(|e| stamp(&self.folder, e.0))
            .collect::<Result<_>>()?;
        self.check_entries()
    }
    pub fn check_entries(&self) -> Result<()> {
        if !self.bound() {
            return Err(CHANGED);
        }
        if !self.frozen.is_empty() {
            inventory(&self.folder, self.owned.iter().map(|e| e.0))?;
        }
        for (index, &(leaf, expected)) in self.owned.iter().enumerate() {
            let current = stamp(&self.folder, leaf)?;
            if current.0 != expected || self.frozen.get(index).is_some_and(|s| *s != current) {
                return Err(CHANGED);
            }
        }
        Ok(())
    }
    pub fn remove(&mut self) -> Result<()> {
        self.check_entries()?;
        self.unlink_owned()
    }
    fn unlink_owned(&mut self) -> Result<()> {
        if !self.bound() {
            return Err(CHANGED);
        }
        while let Some(&(leaf, expected)) = self.owned.last() {
            let current = stamp(&self.folder, leaf)?;
            if current.0 != expected || self.frozen.last().is_some_and(|s| *s != current) {
                return Err(CHANGED);
            }
            // SAFETY: The descriptor and verified basename are valid for unlinkat.
            if unsafe { libc::unlinkat(self.folder.as_raw_fd(), name(leaf).as_ptr(), 0) } != 0 {
                return Err(IO);
            }
            self.owned.pop();
            self.frozen.pop();
        }
        if !self.bound()
            // SAFETY: The parent and bound directory name stay live through unlinkat.
            || unsafe {
                libc::unlinkat(
                    self.parent.as_raw_fd(),
                    name(&self.leaf).as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            } != 0
        {
            return Err(IO);
        }
        self.keep = true;
        Ok(())
    }
    pub fn clean_socket(&self) {
        let mut stat = std::mem::MaybeUninit::uninit();
        let fd = self.folder.as_raw_fd();
        // SAFETY: The descriptor and socket name are live. Read stat only on success.
        unsafe {
            if libc::fstatat(
                fd,
                c"echo.sock".as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
                && stat.assume_init().st_mode & libc::S_IFMT == libc::S_IFSOCK
            {
                libc::unlinkat(fd, c"echo.sock".as_ptr(), 0);
            }
        }
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.keep {
            if matches!(self.leaf.as_str(), "installed" | "installed-s1") {
                let temp = uuid::Uuid::new_v4().to_string();
                if !self.bound() || rename(&self.parent, &self.leaf, &temp).is_err() {
                    return;
                }
                self.leaf = temp;
            }
            // Leave unknown scratch files alone even if they prevent rmdir.
            let _ = self.unlink_owned();
        }
    }
}

#[cfg(test)]
pub(super) fn copy_fixture(source: &Path, root: &Path) -> Result<()> {
    let source = base(source)?;
    inventory(&source, [MODEL.0, "b13171"])?;
    let runtime = dir(&source, "b13171").map_err(|_| INVALID)?;
    inventory(&runtime, RUNTIME.iter().map(|e| e.0))?;
    let mut import = Stage::new(base(root)?)?;
    transfer(&source, MODEL, Some(&mut import), &|| true, &mut |_| {})?;
    let mut bin = Stage::new(dir_current(&import.folder)?)?;
    for &entry in RUNTIME {
        transfer(&runtime, entry, Some(&mut bin), &|| true, &mut |_| {})?;
    }
    rename(&bin.parent, &bin.leaf, "b13171")?;
    bin.retain();
    rename(&import.parent, &import.leaf, "import")?;
    import.retain();
    Ok(())
}
