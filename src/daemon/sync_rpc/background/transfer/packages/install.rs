//! 原子安装已暂存的文件；游戏若抢先写入同名存档，保留游戏刚写的文件。

use std::io;
use std::path::Path;

/// 返回安装后暂存路径是否还存在。
#[cfg(target_os = "linux")]
pub(super) fn install_new(source: &Path, destination: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: Both paths are live, NUL-terminated byte strings.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(false)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sync::runner::testing::FakeRclone;

    #[test]
    fn a_new_local_save_cannot_be_replaced_during_installation() {
        let fake = FakeRclone::new("empty-install-no-replace");
        let temp = fake.dir.join("prepared");
        let save = fake.dir.join("save.dat");
        std::fs::write(&temp, b"cloud backup").unwrap();
        std::fs::write(&save, b"concurrent local progress").unwrap();
        assert_eq!(
            install_new(&temp, &save).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&save).unwrap(), b"concurrent local progress");
        assert_eq!(std::fs::read(&temp).unwrap(), b"cloud backup");
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn install_new(source: &Path, destination: &Path) -> io::Result<bool> {
    std::fs::hard_link(source, destination)?;
    Ok(true)
}

#[cfg(windows)]
pub(super) fn install_new(source: &Path, destination: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let source: Vec<_> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<_> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: Both paths are live, NUL-terminated UTF-16. No replacement flag.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(false)
}
