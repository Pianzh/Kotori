//! 只读取 Kotori 维护的日志。读入有上限，原日志仍按既有方式写入。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
pub(crate) mod launch;

pub(crate) const UI_LOG: &str = "ui.log";
pub(crate) const DAEMON_LOG: &str = "daemon.log";
pub(crate) const UI_CRASH_LOG: &str = "ui-crash.log";

const TAIL_BYTES: u64 = 64 * 1024;

pub(crate) fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(crate) fn open_process_log(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let file = open_append(&path)?;
    Ok((path, file))
}

/// 自身日志文件在进程启动时打开；切换配置不移动仍然打开的文件。
pub(crate) fn startup_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(crate::config::log_dir)
}

#[derive(Clone, Copy)]
pub(crate) enum KotoriLog {
    Ui,
    Daemon,
    Crash,
}

impl KotoriLog {
    pub(crate) fn tail(self, dir: &Path) -> io::Result<Option<String>> {
        match check_directory(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        }
        let name = match self {
            Self::Ui => UI_LOG,
            Self::Daemon => DAEMON_LOG,
            Self::Crash => UI_CRASH_LOG,
        };
        let Some(mut file) = open_regular(&dir.join(name))? else {
            return Ok(None);
        };
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
        let mut tail = Vec::new();
        file.take(TAIL_BYTES).read_to_end(&mut tail)?;
        if len > TAIL_BYTES {
            // 从半行读到的内容不完整，尤其不能依赖它识别敏感字段。
            let start = tail.iter().position(|&byte| byte == b'\n');
            let tail = start.map_or(&[][..], |start| &tail[start + 1..]);
            return Ok(Some(format!(
                "[… 仅显示末尾 64 KiB 内的完整内容 …]\n{}",
                display(tail)
            )));
        }
        Ok(Some(display(&tail)))
    }
}

fn check_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    // SAFETY: geteuid 不接收指针或其他参数。
    let trusted = metadata.mode() & 0o022 == 0 && metadata.uid() == unsafe { libc::geteuid() };
    #[cfg(windows)]
    let trusted = metadata.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        == 0;
    if metadata.is_dir() && trusted {
        Ok(())
    } else {
        Err(io::Error::other("日志目录不是当前用户的普通目录"))
    }
}

fn open_regular(path: &Path) -> io::Result<Option<File>> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(windows)]
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(windows)]
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    // FIFO 不应阻塞打开操作，链接也不能把读取指向别的文件。
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    #[cfg(unix)]
    // SAFETY: geteuid 不接收指针或其他参数。
    let owned_file = metadata.nlink() == 1 && metadata.uid() == unsafe { libc::geteuid() };
    #[cfg(windows)]
    let owned_file = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    if !metadata.is_file() || !owned_file {
        return Err(io::Error::other("日志不是普通的本地文件"));
    }
    Ok(Some(file))
}

/// 日志可能包含终端控制码、非法 UTF-8 和外部程序输出的敏感字段。
/// 原文件只在本机保留；查看器隐藏常见明文凭据行。
fn display(bytes: &[u8]) -> String {
    let mut text = String::new();
    let decoded = String::from_utf8_lossy(bytes);
    let mut chars = decoded.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' if chars.next_if_eq(&'[').is_some() => {
                // CSI（tracing 颜色、光标移动等）。
                if chars
                    .by_ref()
                    .find(|ch| *ch == '\n' || ('\x40'..='\x7e').contains(ch))
                    == Some('\n')
                {
                    text.push('\n');
                }
            }
            '\x1b' if chars.next_if_eq(&']').is_some() => {
                // OSC（标题、超链接、剪贴板等），以 BEL 或 ST 结尾。
                while let Some(next) = chars.next() {
                    if matches!(next, '\x07' | '\n')
                        || (next == '\x1b' && chars.next_if_eq(&'\\').is_some())
                    {
                        if next == '\n' {
                            text.push('\n');
                        }
                        break;
                    }
                }
            }
            '\r' if chars.peek() != Some(&'\n') => text.push('\n'),
            '\n' | '\t' => text.push(ch),
            _ if !ch.is_control() => text.push(ch),
            _ => {}
        }
    }
    let mut shown = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let lower = line.to_ascii_lowercase();
        let sensitive = [
            "authorization",
            "password",
            "passwd",
            "applicationkey",
            "application_key",
            "appkey",
            "app_key",
            "access_key",
            "access-key",
            "secret",
            "token",
            "api_key",
            "api-key",
        ]
        .iter()
        .any(|key| {
            lower.match_indices(key).any(|(start, key)| {
                lower[start + key.len()..]
                    .trim_start_matches([' ', '\t', '\'', '"'])
                    .starts_with(['=', ':'])
                    || lower[..start].ends_with("--")
            })
        });
        if sensitive {
            shown.push_str("[已隐藏可能包含凭据的一行]\n");
        } else {
            shown.push_str(line);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_strips_terminal_controls_and_labeled_secrets() {
        assert_eq!(
            display(b"\x1b[32mready\x1b[0m\r\npassword = hello\n--token abc\n\x1b]8;;https://example.org\x1b\\word\xff"),
            "ready\n[已隐藏可能包含凭据的一行]\n[已隐藏可能包含凭据的一行]\nword�"
        );
    }
}
