use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

const DIRECTORY: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

/// Open each component relative to the already-open parent. A concurrent
/// substitution of an ancestor with a link cannot redirect the file read.
pub(super) fn open_file(path: &Path) -> io::Result<File> {
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY)
        .open("/")?;
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "存档路径必须是绝对路径",
        ));
    }
    while let Some(Component::Normal(part)) = parts.next() {
        let name = CString::new(part.as_bytes())?;
        let end = parts.peek().is_none();
        let flags = if end {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK
        } else {
            DIRECTORY
        };
        // SAFETY: dir is open for this call and name is NUL-terminated. O_CREAT
        // is not set, so openat does not take a mode argument.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful openat gives ownership of a new descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        if end {
            return Ok(file);
        }
        dir = file;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "存档文件路径无效",
    ))
}
