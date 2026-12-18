//! The native app-data root's ancestors are trusted. Recheck both leaves and
//! the open file before mutation. A process with the same user's access can
//! still race a path check and a syscall, or modify an already open inode.
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Seek, Write},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use super::{catalog::Model, Error, Result};

pub(super) struct Paths {
    root: PathBuf,
    pub directory: PathBuf,
    installed: PathBuf,
    partial: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    identity: (u64, u64),
    pub bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

pub(super) struct Opened {
    pub file: File,
    pub stamp: Stamp,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Inventory {
    pub installed: Option<Stamp>,
    pub partial: Option<Stamp>,
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if platform::redirected(&m) => Err(Error::UnsafePath),
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::Filesystem),
    }
}

fn directory(path: &Path) -> Result<bool> {
    match metadata(path)? {
        Some(m) if !m.is_dir() => Err(Error::UnsafePath),
        value => Ok(value.is_some()),
    }
}

fn inspect(path: &Path) -> Result<Option<Stamp>> {
    match metadata(path)? {
        None => Ok(None),
        Some(m) if !m.is_file() => Err(Error::UnsafePath),
        Some(m) => platform::path_stamp(path, m).map(Some),
    }
}

fn ensure(path: &Path, expected: Stamp) -> Result<()> {
    if inspect(path)? != Some(expected) {
        return Err(Error::Conflict);
    }
    Ok(())
}

fn open(path: &Path, expected: Option<Stamp>, writable: bool) -> Result<Opened> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(writable)
        .create_new(expected.is_none());
    platform::no_follow(&mut options);
    let file = options.open(path)?;
    let stamp = platform::stamp(&file)?;
    if expected.is_some_and(|s| s != stamp) {
        return Err(Error::Conflict);
    }
    ensure(path, stamp)?;
    Ok(Opened { file, stamp })
}

fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute()
        || root.components().any(|part| part == Component::ParentDir)
        || root.file_name().is_none()
    {
        return Err(Error::UnsafePath);
    }
    Ok(())
}

impl Paths {
    pub fn new(root: &Path, model: Model) -> Self {
        let directory = root.join("models");
        Self {
            root: root.into(),
            installed: directory.join(model.filename),
            partial: directory.join(format!("{}.part", model.filename)),
            directory,
        }
    }

    fn exists(&self) -> Result<bool> {
        Ok(directory(&self.root)? && directory(&self.directory)?)
    }

    fn check_directory(&self) -> Result<()> {
        if !self.exists()? {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub fn inventory(&self) -> Result<Inventory> {
        validate_root(&self.root)?;
        if !self.exists()? {
            return Ok(Inventory {
                installed: None,
                partial: None,
            });
        }
        Ok(Inventory {
            installed: inspect(&self.installed)?,
            partial: inspect(&self.partial)?,
        })
    }

    pub fn prepare(&self, expected: Option<Stamp>) -> Result<Opened> {
        if !self.exists()? {
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if !directory(&self.root)? {
                builder.recursive(true).create(&self.root)?;
            }
            // Both variants can reach the first install together. Only
            // accept a competing mkdir after checking both directories.
            if !directory(&self.root)? {
                return Err(Error::Conflict);
            }
            if let Err(error) = builder.recursive(false).create(&self.directory) {
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
            self.check_directory()?;
        }
        let inventory = self.inventory()?;
        if inventory.installed.is_some() || inventory.partial != expected {
            return Err(Error::Conflict);
        }
        self.check_directory()?;
        open(&self.partial, inventory.partial, true)
    }

    pub fn installed(&self, expected: Stamp) -> Result<Opened> {
        let inventory = self.inventory()?;
        if inventory.partial.is_some() || inventory.installed != Some(expected) {
            return Err(Error::Conflict);
        }

        open(&self.installed, Some(expected), false)
    }

    pub fn check(&self, opened: &Opened, partial: bool) -> Result<()> {
        let file = &opened.file;
        let stamp = opened.stamp;
        self.check_directory()?;
        if platform::stamp(file)? != stamp {
            return Err(Error::Conflict);
        }
        let (path, other) = if partial {
            (&self.partial, &self.installed)
        } else {
            (&self.installed, &self.partial)
        };
        ensure(path, stamp)?;
        if inspect(other)?.is_some() {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub fn restart(&self, opened: &mut Opened) -> Result<()> {
        self.check(opened, true)?;
        opened.file.set_len(0)?;
        opened.file.rewind()?;
        opened.stamp = platform::stamp(&opened.file)?;
        Ok(())
    }

    pub fn append(&self, opened: &mut Opened, bytes: &[u8]) -> Result<()> {
        self.check(opened, true)?;
        let result = opened.file.write_all(bytes);
        opened.stamp = platform::stamp(&opened.file)?;
        result?;
        Ok(())
    }

    pub fn sync(
        &self,
        opened: &mut Opened,
        sync_all: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<()> {
        opened.file.flush()?;
        sync_all(&opened.file)?;
        #[cfg(windows)]
        {
            // Last-write time may settle only when the writer closes. Keep
            // a checked read handle across close, hashing and publication.
            self.check(opened, true)?;
            let reader = open(&self.partial, Some(opened.stamp), false)?;
            opened.file = reader.file;
            opened.stamp = platform::stamp(&opened.file)?;
        }
        Ok(())
    }

    pub fn publish(&self, opened: &Opened) -> Result<Stamp> {
        self.check(opened, true)?;
        platform::publish(&self.partial, &self.installed)?;
        let stamp = platform::stamp(&opened.file)?;
        if stamp.identity != opened.stamp.identity
            || stamp.bytes != opened.stamp.bytes
            || stamp.modified != opened.stamp.modified
        {
            return Err(Error::Conflict);
        }
        self.check_directory()?;
        ensure(&self.installed, stamp)?;
        Ok(stamp)
    }

    fn remove(&self, path: &Path, stamp: Stamp, handle: Option<File>) -> Result<()> {
        self.check_directory()?;
        ensure(path, stamp)?;
        fs::remove_file(path)?;
        // Windows may defer removal until the last handle closes.
        drop(handle);
        if inspect(path)?.is_some() {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub fn discard(&self, opened: Opened) -> Result<()> {
        self.remove(&self.partial, opened.stamp, Some(opened.file))
    }

    pub fn delete(&self, stamp: Stamp, partial: bool) -> Result<()> {
        self.remove(
            if partial {
                &self.partial
            } else {
                &self.installed
            },
            stamp,
            None,
        )
    }
}

pub(super) use platform::available;

#[cfg(test)]
#[test]
fn native_publish_preserves_both_files_when_destination_exists() {
    let root = tempfile::tempdir().unwrap();
    let partial = root.path().join("model.part");
    let installed = root.path().join("model");
    std::fs::write(&partial, b"candidate").unwrap();
    std::fs::write(&installed, b"original").unwrap();

    // Bypass Paths::check to exercise the final OS-level no-replace guarantee.
    assert!(platform::publish(&partial, &installed).is_err());
    assert_eq!(std::fs::read(&installed).unwrap(), b"original");
    assert_eq!(std::fs::read(&partial).unwrap(), b"candidate");
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::{
        ffi::CString,
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    };

    pub fn redirected(m: &Metadata) -> bool {
        m.is_symlink()
    }

    pub fn no_follow(options: &mut OpenOptions) {
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    pub fn path_stamp(_: &Path, m: Metadata) -> Result<Stamp> {
        from_metadata(m)
    }

    fn from_metadata(m: Metadata) -> Result<Stamp> {
        if !m.is_file() || m.nlink() != 1 {
            return Err(Error::UnsafePath);
        }
        Ok(Stamp {
            identity: (m.dev(), m.ino()),
            bytes: m.len(),
            modified: m.modified()?,
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }

    pub fn stamp(file: &File) -> Result<Stamp> {
        from_metadata(file.metadata()?)
    }

    fn native(path: &Path) -> Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::UnsafePath)
    }

    pub fn available(path: &Path) -> Result<u64> {
        let path = native(path)?;
        let mut info = std::mem::MaybeUninit::uninit();
        // SAFETY: the path is terminated and statvfs initializes info on success.
        if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(Error::Filesystem);
        }
        // SAFETY: statvfs succeeded. Field widths differ across targets.
        let info = unsafe { info.assume_init() };
        u64::try_from(u128::from(info.f_bavail) * u128::from(info.f_frsize))
            .map_err(|_| Error::Filesystem)
    }

    pub fn publish(from: &Path, to: &Path) -> Result<()> {
        let (from, to) = (native(from)?, native(to)?);
        #[cfg(target_os = "macos")]
        // SAFETY: both strings live through the call. EXCL rejects existing destinations.
        let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        // SAFETY: absolute, terminated paths, with no replacement allowed.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc != 0 {
            return Err(Error::Filesystem);
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetFileInformationByHandle, MoveFileExW, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    pub fn redirected(m: &Metadata) -> bool {
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub fn no_follow(options: &mut OpenOptions) {
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    pub fn path_stamp(path: &Path, _: Metadata) -> Result<Stamp> {
        let mut options = OpenOptions::new();
        no_follow(&mut options);
        stamp(&options.access_mode(FILE_READ_ATTRIBUTES).open(path)?)
    }

    pub fn stamp(file: &File) -> Result<Stamp> {
        let m = file.metadata()?;
        if !m.is_file() || redirected(&m) {
            return Err(Error::UnsafePath);
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and info is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(Error::Filesystem);
        }
        if info.nNumberOfLinks != 1 {
            return Err(Error::UnsafePath);
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok(Stamp {
            identity: (info.dwVolumeSerialNumber.into(), index),
            bytes: m.len(),
            modified: m.modified()?,
        })
    }

    fn native(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub fn available(path: &Path) -> Result<u64> {
        let mut bytes = 0;
        // SAFETY: terminated path and a valid output slot. Other outputs are optional.
        if unsafe {
            GetDiskFreeSpaceExW(
                native(path).as_ptr(),
                &mut bytes,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(Error::Filesystem);
        }
        Ok(bytes)
    }

    pub fn publish(from: &Path, to: &Path) -> Result<()> {
        // SAFETY: both strings live through the call. Zero flags forbid replacement.
        if unsafe { MoveFileExW(native(from).as_ptr(), native(to).as_ptr(), 0) } == 0 {
            return Err(Error::Filesystem);
        }
        Ok(())
    }
}
