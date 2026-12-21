//! All names passed here are single components chosen by the writer.
#[cfg(windows)]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unsafe log path")
}

pub(super) type Identity = (u64, u64);

#[cfg(unix)]
pub(super) fn identity(file: &File) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(unsafe_path());
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
pub(super) fn identity(file: &File) -> io::Result<Identity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the open handle and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if !file.metadata()?.is_file()
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.nNumberOfLinks != 1
    {
        return Err(unsafe_path());
    }
    Ok((
        info.dwVolumeSerialNumber.into(),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

pub(super) struct Directory {
    path: PathBuf,
    #[cfg(unix)]
    handle: File,
    #[cfg(windows)]
    _parents: Vec<File>,
}

// Resolve only the platform-owned prefix. The identifier, logs directory
// and any missing components must always pass the no-follow walk.
pub(crate) struct Location {
    requested: PathBuf,
    resolved: OnceLock<PathBuf>,
    #[cfg(unix)]
    base_handle: OnceLock<File>,
}

impl Location {
    pub(crate) fn new(requested: PathBuf) -> Self {
        Self {
            requested,
            resolved: OnceLock::new(),
            #[cfg(unix)]
            base_handle: OnceLock::new(),
        }
    }

    fn base(path: &Path) -> io::Result<&Path> {
        // macOS ends at the identifier. Windows and Linux append "logs".
        let parent = path.parent().ok_or_else(unsafe_path)?;
        if path.ends_with("logs") {
            parent.parent().ok_or_else(unsafe_path)
        } else {
            Ok(parent)
        }
    }

    pub(crate) fn path(&self) -> io::Result<&Path> {
        if let Some(path) = self.resolved.get() {
            return Ok(path);
        }
        let path = &self.requested;
        if !path.is_absolute()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(unsafe_path());
        }
        let mut base = Self::base(path)?;
        loop {
            match base.canonicalize() {
                Ok(root) => {
                    let suffix = path.strip_prefix(base).map_err(|_| unsafe_path())?;
                    return Ok(self.resolved.get_or_init(|| root.join(suffix)));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    base = base.parent().ok_or_else(unsafe_path)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn open(&self, create: bool) -> io::Result<Directory> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let path = self.path()?;
        let base = Self::base(path)?;
        // A validated descriptor pins the base across appends. A path lookup
        // can only confirm its identity, never supply a redirected handle.
        let cached = self.base_handle.get().filter(|handle| {
            let (Ok(a), Ok(b)) = (handle.metadata(), base.symlink_metadata()) else {
                return false;
            };
            (a.dev(), a.ino()) == (b.dev(), b.ino())
        });
        let opened;
        let base_handle = match cached {
            Some(handle) => handle,
            None => {
                opened = walk(&File::open("/")?, base, create)?;
                if self.base_handle.get().is_none() {
                    let _ = self.base_handle.set(opened.try_clone()?);
                }
                &opened
            }
        };
        let handle = walk(
            base_handle,
            path.strip_prefix(base).map_err(|_| unsafe_path())?,
            create,
        )?;
        if create && handle.metadata()?.permissions().mode() & 0o7777 != 0o700 {
            handle.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(Directory {
            path: path.to_owned(),
            handle,
        })
    }

    #[cfg(windows)]
    pub(super) fn open(&self, create: bool) -> io::Result<Directory> {
        let path = self.path()?;
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::*;
        let mut parents = Vec::new();
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        for parent in path
            .ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .filter(|p| p.is_absolute())
        {
            let handle = match options.open(parent) {
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    if let Err(e) = fs::create_dir(parent) {
                        if e.kind() != io::ErrorKind::AlreadyExists {
                            return Err(e);
                        }
                    }
                    options.open(parent)?
                }
                result => result?,
            };
            let meta = handle.metadata()?;
            if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(unsafe_path());
            }
            parents.push(handle);
        }
        Ok(Directory {
            path: path.to_owned(),
            _parents: parents,
        })
    }
}

#[cfg(unix)]
fn walk(root: &File, path: &Path, create: bool) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut current = None;
    for part in path.components() {
        let std::path::Component::Normal(part) = part else {
            continue;
        };
        let parent = current.as_ref().unwrap_or(root);
        let name = std::ffi::CString::new(part.as_bytes())?;
        let open = || open_at(parent, &name, libc::O_RDONLY | libc::O_DIRECTORY);
        current = Some(match open() {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                // SAFETY: the parent handle and NUL-terminated name are live.
                if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                open()?
            }
            result => result?,
        });
    }
    current.map_or_else(|| root.try_clone(), Ok)
}

impl Directory {
    pub(super) fn entries(&self) -> io::Result<fs::ReadDir> {
        fs::read_dir(&self.path)
    }

    #[cfg(unix)]
    fn open_file(&self, name: &str, create: bool, append: bool) -> io::Result<File> {
        use std::os::fd::AsRawFd;
        let name = std::ffi::CString::new(name)?;
        if !create {
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: stat points to writable storage and the name and handle
            // are valid for the call. Check the leaf before opening devices.
            if unsafe {
                libc::fstatat(
                    self.handle.as_raw_fd(),
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatat initialized the structure on success.
            let stat = unsafe { stat.assume_init() };
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
                return Err(unsafe_path());
            }
        }
        let access = if create {
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY
        } else if append {
            libc::O_APPEND | libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        open_at(&self.handle, &name, access)
    }

    #[cfg(windows)]
    fn open_file(&self, name: &str, create: bool, append: bool) -> io::Result<File> {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(!create && !append)
            .append(append)
            .write(create)
            .create_new(create)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(name))
    }

    pub(super) fn existing(&self, name: &str, append: bool) -> io::Result<Option<File>> {
        let file = match self.open_file(name, false, append) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        identity(&file)?;
        Ok(Some(file))
    }

    pub(super) fn keep_private(&self, name: &str, expected: Identity) -> io::Result<()> {
        let file = self.existing(name, false)?.ok_or_else(unsafe_path)?;
        if identity(&file)? != expected {
            return Err(unsafe_path());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o7777 != 0o600 {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(())
    }

    pub(super) fn remove(&self, name: &str, expected: Identity) -> io::Result<()> {
        if self.id(name)? != Some(expected) {
            return Err(unsafe_path());
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let name = std::ffi::CString::new(name)?;
            // SAFETY: both arguments outlive the call. unlinkat never follows the leaf.
            if unsafe { libc::unlinkat(self.handle.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(windows)]
        fs::remove_file(self.path.join(name))
    }

    pub(super) fn id(&self, name: &str) -> io::Result<Option<Identity>> {
        self.existing(name, false)?
            .as_ref()
            .map(identity)
            .transpose()
    }

    pub(super) fn rotate(&self, from: &str, to: &str, id: Identity) -> io::Result<()> {
        if self.id(from)? != Some(id) || self.id(to)?.is_some() {
            return Err(unsafe_path());
        }
        self.rename(from, to)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.handle.as_raw_fd();
            let from = std::ffi::CString::new(from)?;
            let to = std::ffi::CString::new(to)?;
            // SAFETY: both names are live C strings relative to the open directory.
            if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(windows)]
        fs::rename(self.path.join(from), self.path.join(to))
    }

    pub(super) fn replace(
        &self,
        name: &str,
        expected: Option<Identity>,
        data: &[u8],
    ) -> io::Result<Identity> {
        let temp = format!("{}{}", super::TEMP_PREFIX, uuid::Uuid::new_v4());
        let mut file = self.open_file(&temp, true, false)?;
        let id = identity(&file)?;
        let result = (|| {
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            if self.id(&temp)? != Some(id) || self.id(name)? != expected {
                return Err(unsafe_path());
            }
            self.rename(&temp, name)?;
            Ok(id)
        })();
        if result.is_err() {
            let _ = self.remove(&temp, id);
        }
        result
    }

    pub(super) fn probe(&self, prefix: &str) -> io::Result<()> {
        let name = format!("{prefix}-{}", uuid::Uuid::new_v4());
        let mut file = self.open_file(&name, true, false)?;
        let id = identity(&file)?;
        let result = file
            .write_all(b"echo-diagnostic-probe")
            .and_then(|()| file.sync_all());
        drop(file);
        result.and(self.remove(&name, id))
    }
}

#[cfg(unix)]
fn open_at(directory: &File, name: &std::ffi::CStr, access: libc::c_int) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: directory and NUL-terminated name are live. The creation mode is
    // passed as a promoted integer, as required by the variadic interface.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            access | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat just transferred a unique descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}
