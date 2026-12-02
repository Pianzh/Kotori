use std::io;
use std::path::{Path, PathBuf};

use crate::process::ProcEntry;

pub(super) struct Matcher {
    exe: PathBuf,
    name: String,
    canonical_name: Option<String>,
    process_name: Option<String>,
    #[cfg(unix)]
    pe_image: bool,
}

impl Matcher {
    pub(super) fn new(exe: PathBuf, name: String, process_name: Option<&str>) -> Self {
        let canonical_name = exe
            .file_name()
            .map(|file| file.to_string_lossy())
            .filter(|file| file.as_ref() != name.as_str())
            .map(|file| file.into_owned());
        Self {
            #[cfg(unix)]
            pe_image: is_pe_image(&exe).unwrap_or(false),
            exe,
            name,
            canonical_name,
            process_name: process_name.map(str::to_owned),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.exe
    }

    pub(super) fn find(&self) -> io::Result<Vec<ProcEntry>> {
        let entries = crate::process::snapshot()?;
        Ok(entries
            .into_iter()
            .filter(|entry| self.matches(entry))
            .collect())
    }

    fn candidate(&self, entry: &ProcEntry) -> bool {
        entry.matches(&self.name)
            || self
                .canonical_name
                .as_ref()
                .is_some_and(|name| entry.matches(name))
            || self
                .process_name
                .as_ref()
                .is_some_and(|name| entry.matches(name))
    }

    #[cfg(windows)]
    fn matches(&self, entry: &ProcEntry) -> bool {
        self.candidate(entry)
            && entry
                .exe_path()
                .is_some_and(|path| crate::util::same_file(&path, &self.exe))
    }

    #[cfg(unix)]
    fn matches(&self, entry: &ProcEntry) -> bool {
        if !self.candidate(entry) {
            return false;
        }
        if std::fs::read_link(format!("/proc/{}/exe", entry.pid))
            .is_ok_and(|image| image == self.exe || crate::util::same_file(&image, &self.exe))
        {
            return true;
        }
        // Wine may be running under Box64 or FEX. The mapped PE path identifies the
        // game independently of the native host binary and of drive-letter mappings.
        if !self.pe_image {
            return false;
        }
        let Ok(maps) = std::fs::read_to_string(format!("/proc/{}/maps", entry.pid)) else {
            return false;
        };
        maps.lines().any(|line| {
            // The path follows the five fixed columns, and can contain spaces.
            let mut rest = line;
            for _ in 0..5 {
                let Some((_, next)) = rest.trim_start().split_once(char::is_whitespace) else {
                    return false;
                };
                rest = next;
            }
            let path = Path::new(rest.trim_start());
            path == self.exe
                || (path.is_absolute()
                    && path.file_name() == self.exe.file_name()
                    && crate::util::same_file(path, &self.exe))
        })
    }

    pub(super) fn hold(&self, entry: &ProcEntry) -> io::Result<Process> {
        let process = Process::open(entry.pid)?;
        // Acquire the stable OS handle before rechecking the identity.
        if !self.matches(entry) {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(process)
    }

    pub(super) fn stop(
        &self,
        entry: &ProcEntry,
        process: Result<&Process, &io::Error>,
        force: bool,
    ) -> io::Result<()> {
        if self.matches(entry) {
            process
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?
                .stop(force)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn is_pe_image(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::FileExt;

    let file = std::fs::File::open(path)?;
    let mut dos_header = [0; 64];
    file.read_exact_at(&mut dos_header, 0)?;
    if &dos_header[..2] != b"MZ" {
        return Ok(false);
    }
    let offset = u32::from_le_bytes(dos_header[60..64].try_into().expect("PE header offset"));
    let mut signature = [0; 4];
    file.read_exact_at(&mut signature, offset.into())?;
    Ok(&signature == b"PE\0\0")
}

#[cfg(unix)]
pub(super) struct Process(std::os::fd::OwnedFd);

#[cfg(unix)]
impl Process {
    fn open(pid: i32) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        // SAFETY: pidfd_open returns a new fd owned by this caller.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(fd as i32)
        }))
    }

    fn stop(&self, force: bool) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: the owned pidfd names the original process, even after PID reuse.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(super) struct Process(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Process {
    fn open(pid: i32) -> io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE};

        // SAFETY: OpenProcess returns a new handle owned by this caller.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid as u32) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(handle)
        }))
    }

    fn stop(&self, _force: bool) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::TerminateProcess;

        // SAFETY: the owned handle identifies the original process, even after PID reuse.
        if unsafe { TerminateProcess(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
