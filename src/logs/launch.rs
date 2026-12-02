//! 每款游戏只保留最近一次启动的有限输出。启动时用新 inode 原子替换，旧会话即使还在
//! 跑，也只能写自己原来打开的文件。stdout 和 stderr 各自有配额。

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use blake2::{Blake2b256, Digest};
use tokio::process::Command;

const NOTE_BYTES: usize = 4096;
const STREAM_BYTES: usize = 32 * 1024;
const COPY_BYTES: usize = 8192;
const STDOUT_OFFSET: u64 = NOTE_BYTES as u64;
const CURSOR_BYTES: u64 = 8;
const STDERR_OFFSET: u64 = STDOUT_OFFSET + CURSOR_BYTES + STREAM_BYTES as u64;

pub(crate) struct LaunchLog {
    file: File,
    note_len: Arc<AtomicUsize>,
}

impl std::fmt::Debug for LaunchLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchLog").finish_non_exhaustive()
    }
}

impl LaunchLog {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            note_len: self.note_len.clone(),
        })
    }

    pub(crate) fn begin(dir: &Path, id: &str, mode: &str) -> Option<Self> {
        let create = || {
            let directory = private_directory(dir, true)?;
            let path = latest_path(&directory, id);
            let temp = directory.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            let log = Self {
                file,
                note_len: Arc::new(AtomicUsize::new(0)),
            };
            let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
            let publish = log
                .write_note(&format!("{time} · {mode}\n"))
                .and_then(|()| fs::rename(&temp, path));
            if publish.is_err() {
                let _ = fs::remove_file(&temp);
            }
            publish.map(|()| log)
        };
        match create() {
            Ok(log) => Some(log),
            Err(error) => {
                tracing::warn!("无法保存 Wine 启动日志：{error}");
                None
            }
        }
    }

    fn write_note(&self, text: &str) -> io::Result<()> {
        // 发起启动的任务先写元信息，成功启动后由监管任务续写；两个 relay 分别写自己的分区。
        let offset = self.note_len.load(Ordering::Relaxed);
        let bytes = text.as_bytes();
        let len = bytes.len().min(NOTE_BYTES - offset);
        self.file.write_all_at(&bytes[..len], offset as u64)?;
        self.note_len.store(offset + len, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn note(&self, text: &str) {
        if let Err(error) = self.write_note(text) {
            tracing::warn!("无法写入 Wine 启动日志：{error}");
        }
    }

    pub(crate) fn attach(&self, command: &mut Command) {
        let redirects = self
            .pipe(false)
            .and_then(|stdout| Ok((stdout, self.pipe(true)?)));
        match redirects {
            Ok((stdout, stderr)) => {
                command.stdout(stdout).stderr(stderr);
            }
            Err(error) => {
                self.note("无法捕获 stdout/stderr；进程输出仍写往原来的位置。\n");
                tracing::warn!("无法捕获 Wine 进程输出：{error}");
            }
        }
    }

    fn pipe(&self, stderr: bool) -> io::Result<Stdio> {
        let (read, write) = io::pipe()?;
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("launch-log-relay");
        if stderr {
            // 子进程的 stderr 留给私有日志文件；它的 stdout 对接原来的 stderr。
            // SAFETY: F_DUPFD_CLOEXEC 返回一个独立且由调用方拥有的 fd。
            let fd = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            command
                .arg("--stderr")
                .stdout(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let mut relay = command
            .stdin(read)
            .stderr(self.file.try_clone()?)
            .process_group(0)
            .spawn()?;
        // relay 有意活得比 daemon 久：普通 shutdown 时已经启动的游戏仍可写输出，
        // 不会因为管道读端提前关闭收到 SIGPIPE。读到 EOF 后 relay 自己退出。
        tokio::spawn(async move {
            let _ = relay.wait().await;
        });
        Ok(write.into())
    }
}

fn private_directory(root: &Path, create: bool) -> io::Result<PathBuf> {
    let dir = root.join("wine-launches");
    if create {
        fs::create_dir_all(root)?;
    }
    super::check_directory(root)?;
    if create
        && let Err(error) = DirBuilder::new().mode(0o700).create(&dir)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let meta = fs::symlink_metadata(&dir)?;
    // SAFETY: geteuid 不接收指针或其他参数。
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other("Wine 日志目录须仅由当前用户访问"));
    }
    Ok(dir)
}

fn latest_path(dir: &Path, id: &str) -> PathBuf {
    // 游戏 ID 来自用户配置，不能成为路径片段（包含 /、.. 等也没关系）。
    let hex: String = Blake2b256::digest(id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    dir.join(format!("{hex}.log"))
}

pub(crate) fn remove(dir: &Path, id: &str) -> io::Result<()> {
    match private_directory(dir, false).and_then(|dir| fs::remove_file(latest_path(&dir, id))) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn latest(dir: &Path, id: &str) -> io::Result<Option<String>> {
    let dir = match private_directory(dir, false) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(file) = super::open_regular(&latest_path(&dir, id))? else {
        return Ok(None);
    };
    let header = read_region(&file, 0, NOTE_BYTES)?;
    let mut text = super::display(trim_nul(&header));
    for (label, offset) in [("stdout", STDOUT_OFFSET), ("stderr", STDERR_OFFSET)] {
        let (bytes, truncated) = read_stream(&file, offset)?;
        let bytes = if truncated {
            // 从换行开始显示；单行超过配额时仍保留该行的末尾。
            let start = bytes.iter().position(|&byte| matches!(byte, b'\n' | b'\r'));
            start
                .filter(|&start| start + 1 < bytes.len())
                .map_or(&bytes[..], |start| &bytes[start + 1..])
        } else {
            &bytes
        };
        let stream = super::display(bytes);
        text.push_str(&format!("\n── {label} ──\n"));
        if truncated {
            text.push_str("[… 较早输出已省略，仅保留末尾 32 KiB …]\n");
        }
        if stream.is_empty() {
            text.push_str("（暂无输出）\n");
        } else {
            text.push_str(&stream);
            text.push('\n');
        }
    }
    Ok(Some(text))
}

fn read_stream(file: &File, offset: u64) -> io::Result<(Vec<u8>, bool)> {
    let cursor = || {
        read_region(file, offset, CURSOR_BYTES as usize)
            .map(|bytes| <[u8; 8]>::try_from(bytes).map_or(0, u64::from_le_bytes))
    };
    for _ in 0..8 {
        let snapshot = cursor()?;
        let end = snapshot >> 1;
        let limit = STREAM_BYTES as u64;
        let mut bytes = read_region(file, offset + CURSOR_BYTES, end.min(limit) as usize)?;
        if cursor()? != snapshot {
            continue;
        }
        if end > limit && bytes.len() == STREAM_BYTES {
            bytes.rotate_left((end % limit) as usize);
        }
        // 写到一半遇上更新或断电，先跳过可能正被覆盖的旧数据，仍可读已写入的末尾。
        let overwritten = if snapshot & 1 == 0 {
            0
        } else {
            (end.min(limit) + COPY_BYTES as u64).saturating_sub(limit) as usize
        };
        bytes.drain(..overwritten.min(bytes.len()));
        return Ok((bytes, end > limit || overwritten > 0));
    }
    Err(io::Error::other("日志正在更新，请重新刷新"))
}

fn read_region(file: &File, offset: u64, size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; size];
    let mut read = 0;
    while read < size {
        let count = file.read_at(&mut bytes[read..], offset + read as u64)?;
        if count == 0 {
            break;
        }
        read += count;
    }
    bytes.truncate(read);
    Ok(bytes)
}

fn trim_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |i| i + 1);
    &bytes[..end]
}

/// 这个隐藏入口只处理已打开的标准流，不接受路径，不读配置或启动运行时。
pub(crate) fn relay(stderr: bool) -> io::Result<()> {
    // SAFETY: 进程启动时三个标准 fd 已由 Command 配好；本分支独占使用，随后退出。
    let input = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    let output = unsafe { File::from_raw_fd(libc::STDOUT_FILENO) };
    let log = unsafe { File::from_raw_fd(libc::STDERR_FILENO) };
    let offset = if stderr { STDERR_OFFSET } else { STDOUT_OFFSET };
    if log.metadata()?.is_file() {
        copy_stream(input, output, &log, offset)?;
    }
    Ok(())
}

fn copy_stream(
    mut input: impl Read,
    mut output: impl Write,
    log: &File,
    offset: u64,
) -> io::Result<()> {
    let mut buffer = [0; COPY_BYTES];
    let mut saved = 0u64;
    let mut capture = true;
    let mut forward = true;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        if capture {
            let pos = (saved % STREAM_BYTES as u64) as usize;
            let first = count.min(STREAM_BYTES - pos);
            let data = offset + CURSOR_BYTES;
            let end = saved + count as u64;
            // 奇数表示正在写；读端看到游标变化就重取，避免读到半轮覆盖。
            capture = log
                .write_all_at(&((saved << 1) | 1).to_le_bytes(), offset)
                .and_then(|()| log.write_all_at(&buffer[..first], data + pos as u64))
                .and_then(|()| {
                    if first < count {
                        log.write_all_at(&buffer[first..count], data)
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| log.write_all_at(&(end << 1).to_le_bytes(), offset))
                .is_ok();
            saved = end;
        }
        // A closed terminal / redirected pipe doesn't prevent capturing the rest.
        if forward && output.write_all(&buffer[..count]).is_err() {
            forward = false;
        }
    }
}

#[cfg(test)]
mod tests;
