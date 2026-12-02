//! 密钥环本身：一个 [`Keyring`] 背后可能是四种存储里的哪一种，以及"现在用的是
//! 哪一种"。
//!
//! 这里管选择与状态，`entries` 管读写单条凭据，`migration` 管复制和核对。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::encrypted::EncryptedFile;
use super::plain::PlainFile;
use super::{PROBE_ACCOUNT, SERVICE, SecretError, SecretKey, StoreKind, TOOL_ENV, backend_name};
use crate::config::CredentialStorage;
use crate::util::exec::Quiet;

/// Where a [`Keyring`] keeps its entries.
#[derive(Debug, Clone)]
enum Backend {
    /// The platform's own store, driven through `secret-tool`.
    Tool(PathBuf),
    UnavailableSystem(SecretError),
    /// 明文文件(权限 0600)—— **默认落点**(见 [`plain`])。
    PlainFile(PlainFile),
    /// A file sealed with a master password the user chose; the opt-in
    /// "stricter" tier (see [`encrypted`]).
    EncryptedFile(EncryptedFile),
    /// Nothing to persist to: hold the secrets for this session only.
    Memory(Arc<Mutex<HashMap<SecretKey, String>>>),
}

/// Name of the platform store, for [`StoreKind::System`].
fn describe_backend(keyring: &Keyring) -> &'static str {
    match &keyring.backend {
        Backend::Tool(_) | Backend::UnavailableSystem(_) => backend_name(),
        Backend::PlainFile(_) => "明文凭据文件（权限 0600）",
        Backend::EncryptedFile(_) => "主密码加密文件",
        Backend::Memory(_) => "内存（仅本次会话）",
    }
}

/// Handle to a secret store.
///
/// 新配置默认使用配置目录下权限 0600 的明文文件。
#[derive(Debug, Clone)]
pub struct Keyring {
    backend: Backend,
}

impl Keyring {
    /// Use a specific `secret-tool` binary.
    pub fn with_tool(tool: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::Tool(tool.into()),
        }
    }

    /// A store that lives only as long as this process.
    pub fn memory() -> Self {
        Self {
            backend: Backend::Memory(Arc::new(Mutex::new(HashMap::new()))),
        }
    }

    /// 明文凭据文件(权限 0600)。文件不存在就是"还没存过",写的时候才建。
    pub fn plain_file(path: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::PlainFile(PlainFile::new(path)),
        }
    }

    /// A master-password file. It may be locked; unlocking is separate.
    ///
    pub fn encrypted_file(path: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::EncryptedFile(EncryptedFile::new(path)),
        }
    }

    /// Wrap a file store that has already been opened (and possibly unlocked).
    ///
    /// Handles are cheap and share their unlock state, so this is how a caller
    /// keeps a store it just unlocked instead of starting over — which would
    /// mean deriving the key a second time and, worse, appearing locked again.
    pub fn from_encrypted(file: EncryptedFile) -> Self {
        Self {
            backend: Backend::EncryptedFile(file),
        }
    }

    /// 按配置打开，不因为另一个桌面服务上线或下线而换库。
    pub fn open_at(
        configured: Option<CredentialStorage>,
        encrypted_path: &Path,
        plain_path: &Path,
        portable: bool,
    ) -> Self {
        use CredentialStorage::*;
        let storage = configured.unwrap_or_else(|| {
            // 旧版可能已把凭据搬进密钥环。没找到任何文件时，不能把当前桌面的
            // 密钥环不可用当作没有旧凭据。路径访问错误也按可能存在处理。
            let may_exist = |path| {
                !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            };
            if may_exist(encrypted_path) {
                EncryptedFile
            } else if may_exist(plain_path) || portable || !cfg!(target_os = "linux") {
                PlainFile
            } else {
                System
            }
        });
        match storage {
            PlainFile => Self::plain_file(plain_path),
            EncryptedFile => Self::encrypted_file(encrypted_path),
            System => {
                let tool = if portable {
                    Err(SecretError::Command("便携配置不能使用系统密钥环".into()))
                } else {
                    Self::system_handle()
                };
                tool.unwrap_or_else(|error| Self {
                    backend: Backend::UnavailableSystem(error),
                })
            }
        }
    }

    /// The encrypted-file backend, if that is what this handle is.
    pub fn encrypted_store(&self) -> Option<&EncryptedFile> {
        match &self.backend {
            Backend::EncryptedFile(file) => Some(file),
            _ => None,
        }
    }

    /// Which store is in use, for the settings page.
    pub fn kind(&self) -> StoreKind {
        match &self.backend {
            Backend::Tool(_) | Backend::UnavailableSystem(_) => StoreKind::System {
                backend: describe_backend(self).to_string(),
            },
            Backend::PlainFile(file) => StoreKind::PlainFile {
                path: file.path().display().to_string(),
            },
            Backend::EncryptedFile(file) => StoreKind::EncryptedFile {
                path: file.path().display().to_string(),
                locked: !file.is_unlocked(),
            },
            Backend::Memory(_) => StoreKind::SessionOnly,
        }
    }

    /// Detect the system keyring, or explain what is missing.
    ///
    pub fn system() -> Result<Self, SecretError> {
        let keyring = Self::system_handle()?;
        keyring.probe()?;
        Ok(keyring)
    }

    /// 确认可以写入所选系统密钥环；只在用户主动切换且没有凭据可用来核对时调用。
    pub fn verify_system_writable(&self) -> Result<(), SecretError> {
        let account = format!("{PROBE_ACCOUNT}-{}", uuid::Uuid::new_v4());
        let attributes = ["service", SERVICE, "account", account.as_str()];
        let mut store = vec!["store", "--label=kotori: storage check"];
        store.extend(attributes);
        let written = self.run(&store, Some("kotori storage check"))?;
        if !written.status.success() {
            return Err(SecretError::from_stderr(&String::from_utf8_lossy(
                &written.stderr,
            )));
        }
        let mut lookup = vec!["lookup"];
        lookup.extend(attributes);
        let checked = self.run(&lookup, None);
        let mut clear = vec!["clear"];
        clear.extend(attributes);
        if !self.run(&clear, None)?.status.success() {
            return Err(SecretError::Command(
                "无法清除系统密钥环中的测试条目".into(),
            ));
        }
        let checked = checked?;
        if !checked.status.success()
            || String::from_utf8_lossy(&checked.stdout).trim_end() != "kotori storage check"
        {
            return Err(SecretError::Command("系统密钥环没有读回测试条目".into()));
        }
        Ok(())
    }

    fn system_handle() -> Result<Self, SecretError> {
        if !cfg!(target_os = "linux") {
            return Err(SecretError::BackendUnsupported(backend_name()));
        }

        // The explicit override wins, but it must go through the same probe:
        // an override that points at a present-but-dead tool is exactly the
        // situation this check exists for.
        let tool = match std::env::var_os(TOOL_ENV) {
            Some(path) => Some(PathBuf::from(path)).filter(|path| path.is_file()),
            None => crate::util::executor::find_binary("secret-tool"),
        }
        .ok_or(SecretError::BackendMissing)?;

        Ok(Self::with_tool(tool))
    }

    /// Ask the backend a question it can always answer.
    ///
    /// A lookup for an entry that cannot exist is the cheapest real round trip:
    /// it fails with empty stderr when the store is healthy (the entry is
    /// simply absent) and with the D-Bus error when nothing is listening.
    pub fn probe(&self) -> Result<(), SecretError> {
        match &self.backend {
            // Nothing to be missing.
            Backend::Memory(_) => return Ok(()),
            // 明文文件:后端就是文件本身,没有"在不在跑"这回事。
            Backend::PlainFile(_) => return Ok(()),
            // The file is the backend; whether it is *unlocked* is a separate
            // question that `kind()` answers.
            Backend::EncryptedFile(file) => {
                return if file.exists() || file.is_unlocked() {
                    Ok(())
                } else {
                    Err(SecretError::Locked)
                };
            }
            Backend::Tool(_) => {}
            Backend::UnavailableSystem(error) => return Err(error.clone()),
        }
        let output = self.run(
            &["lookup", "service", SERVICE, "account", PROBE_ACCOUNT],
            None,
        )?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Ok(())
        } else {
            Err(SecretError::from_stderr(&stderr))
        }
    }

    /// True when secrets are held in memory and lost on restart.
    pub fn is_ephemeral(&self) -> bool {
        matches!(self.backend, Backend::Memory(_))
    }

    /// Name of the store, for the settings page.
    pub fn describe(&self) -> String {
        match &self.backend {
            Backend::Tool(tool) => format!("{} ({})", backend_name(), tool.display()),
            Backend::UnavailableSystem(_) => format!("{}（不可用）", backend_name()),
            Backend::PlainFile(file) => format!(
                "明文凭据文件 {}（权限 0600，只有你能读）",
                file.path().display()
            ),
            Backend::EncryptedFile(file) => format!(
                "主密码加密文件 {}（{}）",
                file.path().display(),
                if file.is_unlocked() {
                    "已解锁"
                } else {
                    "已锁定，需要主密码"
                }
            ),
            Backend::Memory(_) => "内存（连凭据文件都写不下去：检查配置目录的写权限）".to_string(),
        }
    }

    /// `pub(crate)`：测试要能确认"内存那一级从不 shell 出去"。
    pub(crate) fn run(
        &self,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Result<std::process::Output, SecretError> {
        let Backend::Tool(tool) = &self.backend else {
            return Err(SecretError::Command("这个存储不需要外部命令".to_string()));
        };
        let mut command = Command::new(tool);
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // `secret-tool` 也是控制台程序:Windows 上它不该弹窗(见 `util::exec`)。
            .quiet();

        let mut child = command
            .spawn()
            .map_err(|e| SecretError::Command(format!("{}: {e}", tool.display())))?;

        // 子进程可能**没读 stdin 就已经退出了**(密钥环没在跑时 `secret-tool` 正是
        // 如此:往 stderr 报一句然后 exit 1)⇒ 这一次写会拿到 EPIPE。真正的答案在
        // 退出码和 stderr 里,所以这里只记下来、不提前返回 —— 否则同一个故障会时而
        // 报「密钥环没有在运行」、时而报「Broken pipe」,而后者对用户毫无意义。
        let mut write_error = None;
        if let Some(value) = stdin {
            let mut pipe = child
                .stdin
                .take()
                .ok_or_else(|| SecretError::Command("无法写入 secret-tool 标准输入".to_string()))?;
            if let Err(e) = pipe
                .write_all(value.as_bytes())
                .and_then(|_| pipe.write_all(b"\n"))
            {
                write_error = Some(e);
            }
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child
                .try_wait()
                .map_err(|e| SecretError::Command(e.to_string()))?
                .is_some()
            {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SecretError::Command(
                    "系统密钥环没有及时响应；请检查当前桌面的密钥环是否已解锁".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child
            .wait_with_output()
            .map_err(|e| SecretError::Command(e.to_string()))?;

        // 写不进去、命令却"成功" = 凭据根本没存下来,不许当成功。
        if output.status.success()
            && let Some(e) = write_error
        {
            return Err(SecretError::Command(e.to_string()));
        }
        Ok(output)
    }
}

mod entries;
mod migration;
