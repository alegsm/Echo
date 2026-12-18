//! Private, nonblocking parent pipes. Only Q4 inherits a verified model descriptor.
use std::{
    ffi::CString,
    fs::File,
    io::{self, PipeReader, PipeWriter},
    os::{
        fd::{AsRawFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Identity(u64, u64, i64, i64);

pub(super) fn identity(path: &Path) -> Result<Identity, ()> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().map_err(|_| ())?;
    if !m.is_file() || m.mode() & 0o111 == 0 {
        return Err(());
    }
    Ok(Identity(m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

pub(super) fn spawn(
    path: &Path,
    model: Option<RawFd>,
) -> Result<(libc::pid_t, PipeWriter, PipeReader, RawFd), ()> {
    let (reader, input) = io::pipe().map_err(|_| ())?;
    let (output, writer) = io::pipe().map_err(|_| ())?;
    let null = File::options()
        .write(true)
        .open("/dev/null")
        .map_err(|_| ())?;
    let target = null.as_raw_fd();
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| ())?;
    let mut pid = 0;
    let descriptors = [
        (reader.as_raw_fd(), 0),
        (writer.as_raw_fd(), 1),
        (target, 2),
    ];
    let mut descriptors = descriptors.into_iter().chain(model.map(|fd| (fd, target)));
    if descriptors.clone().any(|(fd, _)| fd < 3) {
        return Err(());
    }
    // SAFETY: descriptor owners, path and terminated pointer arrays live
    // through spawn. Darwin CLOEXEC_DEFAULT excludes unrelated parent FDs.
    unsafe {
        for fd in [input.as_raw_fd(), output.as_raw_fd()] {
            if libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) < 0 {
                return Err(());
            }
        }
        let mut attrs = std::ptr::null_mut();
        let mut actions = std::ptr::null_mut();
        if libc::posix_spawnattr_init(&mut attrs) != 0 {
            return Err(());
        }
        if libc::posix_spawn_file_actions_init(&mut actions) != 0 {
            libc::posix_spawnattr_destroy(&mut attrs);
            return Err(());
        }
        let null = std::ptr::null_mut();
        let argv = [path.as_ptr().cast_mut(), null];
        let ok =
            libc::posix_spawnattr_setflags(&mut attrs, libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16)
                == 0
                && descriptors.all(|(fd, to)| {
                    libc::posix_spawn_file_actions_adddup2(&mut actions, fd, to) == 0
                })
                && libc::posix_spawn(
                    &mut pid,
                    path.as_ptr(),
                    &actions,
                    &attrs,
                    argv.as_ptr(),
                    [null].as_ptr(),
                ) == 0;
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attrs);
        if !ok {
            return Err(());
        }
    }
    Ok((pid, input, output, target))
}
