//! kopia 引擎：内容寻址的仓库，一版一个快照。
//!
//! ## 一版到底是什么
//!
//! kopia 快照的是**目录树**，而一个游戏的存档位置散在好几个地方——`snapshot
//! create` 收到多个路径会拍出**多个快照**（每个源一个 ID，实测），那样"回到某一
//! 时刻"就得靠一堆 ID 拼。所以这一版先按 zip 那条路的老规矩摆成一个目录
//! （[`archive::materialize`]：`<key>/<相对路径>` 加一份 `kotori-manifest.json`），
//! 再对它拍**一次**快照。于是：
//!
//!   * 一个游戏一个版本 = 一个快照，回退是"恢复那一个"，不是"拼好几个"；
//!   * 恢复出来的目录结构与 zip 里的一模一样，`archive::plan` 那套合并判定原样
//!     复用——ADR-012 的"只取新的""本地独有文件不删"在 kopia 下也一样成立。
//!
//! ## 两个坑（都实测过）
//!
//!   * `snapshot delete` **默认只演练**，必须带 `--delete`（见 `kopia_args`）；
//!   * kopia 默认往 `~/.cache/kopia` 写日志，那个目录不存在时每一步都吐一行
//!     `write error: unable to open log file`。所以 `KOPIA_LOG_DIR` 必须指到我们
//!     自己的数据目录下（沙箱、干净账户、CI 里都会遇到）。
//!
//! ## 连接状态
//!
//! `KOPIA_CONFIG_PATH` 指向的那份配置是"连上了"的唯一凭据。它不在时先 `connect`
//! 再 `create`（桶里可能已经有仓库，也可能没有）；它在了就直接用。桶/prefix 换了
//! 要重连，所以那份配置旁边还记着当时连的是哪儿（[`Kopia::target_marker`]）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::config::SyncConfig;
use crate::secrets::{Keyring, SecretKey};
use crate::util::exec::Quiet;

/// 「连仓库 / 建仓库」这一步在进程内**串行**：daemon 启动时的索引刷新与用户那次
/// 上传会同时进来，两个 `kopia repository create` 撞在一起时后一个会失败
/// （PLATFORMS 2026-09-24 记过这个现象：两个 create 进程重叠）。每次同步都会新建
/// 一个引擎对象，所以这把锁必须是**跨实例**的进程级静态量。
static REPOSITORY_INIT: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

use super::super::SyncError;
use super::super::archive::{self, Manifest, PackReport};
use super::super::cloud::{CloudGame, PackIdentity};
use super::super::save_targets::SaveTarget;
use super::super::scratch::ScratchDir;
use super::kopia_args as args;
use super::kopia_parse as parse;

/// 默认仓库密码。**所有端一致**，这样双系统/多机互通，而且"自己下载 kopia
/// 读"的人知道该试什么。用户可以在设置页自己设一个更强的。
pub(super) const DEFAULT_PASSWORD: &str = "kotori";

/// 一次 kopia 调用的时间上限。
pub(super) const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// kopia 0.22 的仓库与快照。
pub(super) struct Kopia {
    binary: PathBuf,
    settings: SyncConfig,
    keyring: Keyring,
    /// 数据目录下属于 kopia 的一切。**不放存档目录旁边**，也不进 git。
    home: PathBuf,
    /// 仓库放在一个本地目录（`KOTORI_KOPIA_REPOSITORY`）而不是 B2。
    /// 测试与"仓库放 NAS 上"这两种情况共用它。
    local_repository: Option<PathBuf>,
}

impl Kopia {
    pub(super) fn new(settings: SyncConfig, keyring: Keyring) -> Result<Self, SyncError> {
        // 设置页可以指点位置（目录或完整路径），`KOTORI_KOPIA` 与 PATH 是它后面的
        // 两步 —— 顺序与理由见 [`crate::sync::executables`]。
        let binary =
            crate::sync::find_kopia(&settings.kopia_binary).ok_or_else(|| {
                SyncError::EngineMissing {
                    engine: "kopia",
                    detail: "找不到 kopia（≥0.22）：在设置页填上它的位置，或者 Arch: sudo pacman -S archlinuxcn/kopia"
                        .to_string(),
                }
            })?;
        let home = crate::config::data_dir().join("kopia");
        Ok(Self {
            binary,
            settings,
            keyring,
            home,
            local_repository: local_repository_from_env(),
        })
    }

    #[cfg(test)]
    pub(super) fn with_binary(binary: PathBuf, settings: SyncConfig, keyring: Keyring) -> Self {
        Self {
            binary,
            settings,
            keyring,
            home: crate::config::data_dir().join("kopia"),
            local_repository: local_repository_from_env(),
        }
    }

    /// 把 kopia 的家挪到别处。只给测试用：一次测试绝不该碰真实数据目录。
    #[cfg(test)]
    pub(super) fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = home.into();
        self
    }

    /// 把仓库钉在一个本地目录上。只给测试用（生产路径走 `KOTORI_KOPIA_REPOSITORY`）。
    #[cfg(test)]
    pub(super) fn with_local_repository(mut self, path: impl Into<PathBuf>) -> Self {
        self.local_repository = Some(path.into());
        self
    }

    pub(super) fn describe(&self) -> String {
        format!("kopia ({})", self.binary.display())
    }

    fn config_path(&self) -> PathBuf {
        self.home.join("repository.config")
    }

    /// 记着这份配置连的是哪个桶——设置改了就得重连，否则会拿旧桶当新桶用。
    fn target_marker(&self) -> PathBuf {
        self.home.join("target.txt")
    }

    /// `KOTORI_KOPIA_REPOSITORY`：把仓库放到一个本地目录（NAS、挂在别处的盘），
    /// 而不是 B2。见 `kopia_args` 里那段说明——布局与 B2 完全一致，只是仓库在哪不同。
    fn local_repository(&self) -> Option<PathBuf> {
        self.local_repository.clone()
    }

    fn current_target(&self) -> String {
        match self.local_repository() {
            Some(path) => format!("filesystem:{}", path.display()),
            None => {
                // endpoint 也算这条身份的一部分：换过 endpoint 之后，旧的
                // repository.config 指向的是**另一个目标**，直接复用会让用户
                // "地址看着改了、同步还是老样子"（BUG-21）。B2 凭据本身不进这里
                // —— 凭据是 secret，作废连接走 `set_credentials` 那条路。
                let endpoint = self.settings.endpoint.trim().trim_end_matches('/');
                format!(
                    "{}/{}/{endpoint}",
                    self.settings.bucket.trim().trim_matches('/'),
                    args::repo_prefix(&self.settings)
                )
            }
        }
    }

    /// 子进程该看到的环境。
    ///
    /// 密码走环境变量，**绝不进 argv**。`KOPIA_USE_KEYRING=false` 是刻意的：
    /// 让 kopia 自己去翻 gnome-keyring 会在没有桌面会话的地方（CI、SSH）报一堆
    /// 用不上的错，而密码本来就在我们自己的凭据库里。
    fn env(&self) -> Result<Vec<(String, String)>, SyncError> {
        let password = self
            .keyring
            .get(SecretKey::KopiaPassword)
            .map_err(|e| SyncError::Command(e.to_string()))?
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_PASSWORD.to_string());

        Ok(vec![
            (
                "KOPIA_CONFIG_PATH".to_string(),
                self.config_path().to_string_lossy().to_string(),
            ),
            (
                "KOPIA_CACHE_DIRECTORY".to_string(),
                self.home.join("cache").to_string_lossy().to_string(),
            ),
            (
                "KOPIA_LOG_DIR".to_string(),
                self.home.join("logs").to_string_lossy().to_string(),
            ),
            ("KOPIA_PASSWORD".to_string(), password),
            ("KOPIA_USE_KEYRING".to_string(), "false".to_string()),
            ("KOPIA_CHECK_FOR_UPDATES".to_string(), "false".to_string()),
        ])
    }

    /// B2 的连接凭据。**只能进 argv**，见 `kopia_args` 的说明。
    fn credentials(&self) -> Result<(String, String), SyncError> {
        let read = |key: SecretKey| {
            self.keyring
                .get(key)
                .map_err(|e| SyncError::Command(e.to_string()))
        };
        let missing = |what: &str| SyncError::Config(format!("密钥环里没有{what}"));
        let key_id = read(SecretKey::B2KeyId)?.ok_or_else(|| missing("B2 key id"))?;
        let key = read(SecretKey::B2AppKey)?.ok_or_else(|| missing("B2 application key"))?;
        Ok((key_id, key))
    }

    fn prepare_dirs(&self) -> Result<(), SyncError> {
        for dir in [
            self.home.clone(),
            self.home.join("cache"),
            self.home.join("logs"),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|e| SyncError::Command(format!("无法创建 {}: {e}", dir.display())))?;
        }
        Ok(())
    }

    pub(super) async fn run(
        &self,
        argv: &[String],
        timeout: Duration,
    ) -> Result<String, SyncError> {
        let stdout = self.run_stdout(argv, timeout, None).await?;
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }

    pub(super) async fn run_stdout(
        &self,
        argv: &[String],
        timeout: Duration,
        cache_dir: Option<&Path>,
    ) -> Result<Vec<u8>, SyncError> {
        self.prepare_dirs()?;
        let env = self.env()?;
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(argv)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // 同步是后台动作,但它起的是个控制台程序 —— 没有这一下,每同步一次
            // 用户桌面上就闪一个黑框(见 `util::exec`)。
            .quiet();
        if let Some(cache_dir) = cache_dir {
            command.env("KOPIA_CACHE_DIRECTORY", cache_dir);
        }

        let child = command
            .spawn()
            .map_err(|e| SyncError::Command(format!("无法执行 {}: {e}", self.binary.display())))?;

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                SyncError::Command(format!(
                    "kopia {} 超过 {:?} 未完成",
                    command_label(argv),
                    timeout
                ))
            })?
            .map_err(|e| SyncError::Command(format!("无法执行 {}: {e}", self.binary.display())))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = if stderr.trim().is_empty() {
                format!("退出码 {:?}", output.status.code())
            } else {
                // 认得出的失败给一句"该去检查什么"(BUG-7:原始 stderr 直接
                // 透传,让"改了桶名"看起来像"没生效"),kopia 原话保留在后。
                super::diagnostics::explain_kopia_failure(&stderr)
            };
            return Err(SyncError::Command(format!(
                "kopia {} 失败: {detail}",
                command_label(argv)
            )));
        }

        Ok(output.stdout)
    }

    /// 需要"已经连上仓库"的每一步都先过这里。
    pub(super) async fn ensure_connected(&self) -> Result<(), SyncError> {
        self.connect(true).await
    }

    pub(super) async fn connect_existing(&self) -> Result<(), SyncError> {
        self.connect(false).await
    }

    pub(super) async fn fresh_read_cache(&self, work_dir: &Path) -> Result<ScratchDir, SyncError> {
        self.connect_existing().await?;
        // Kopia 只接受绝对路径作为 KOPIA_CACHE_DIRECTORY 的覆盖值。
        let root = std::path::absolute(work_dir)
            .map_err(|e| SyncError::Command(format!("无法解析 kopia 临时缓存目录: {e}")))?;
        ScratchDir::new(&root).map_err(SyncError::Command)
    }

    async fn connect(&self, create_if_needed: bool) -> Result<(), SyncError> {
        if self.connected_to_current_target() {
            return Ok(());
        }
        // 建仓库这一段串行（理由见 `REPOSITORY_INIT`）。
        let _guard = REPOSITORY_INIT.lock().await;
        // 拿到锁之后再确认一次：并发的另一条路可能刚把它建好。
        if self.connected_to_current_target() {
            return Ok(());
        }
        let target = self.current_target();

        // 本地目录仓库不需要 B2 凭据；B2 仓库要（而且那两个值只能进 argv，
        // 见 `kopia_args` 的说明）。
        let (connect, create) = match self.local_repository() {
            Some(path) => {
                let path = path.to_string_lossy().to_string();
                (
                    args::connect_filesystem_args(&path),
                    args::create_filesystem_args(&path),
                )
            }
            None => {
                let (key_id, key) = self.credentials()?;
                (
                    args::connect_args(&self.settings, &key_id, &key),
                    args::create_args(&self.settings, &key_id, &key),
                )
            }
        };

        // 先连：桶里已经有仓库（换机器、或者配置被删了）时就该连，而不是建。
        let connect_error = match self.run(&connect, COMMAND_TIMEOUT).await {
            Ok(_) => {
                self.remember_target(&target)?;
                return Ok(());
            }
            Err(error) if !create_if_needed => return Err(error),
            Err(error) => error,
        };
        // 桶里还没有仓库：建一个。
        //
        // ⚠ 建也失败时**两个错都要说**：从前这里只回 connect 那句（"repository not
        // initialized in the provided storage"），而那本来就是"还没有仓库"的正常
        // 回答 —— 真正的原因（磁盘满、没权限、路径不可写）全被吞掉了，现场只剩一句
        // 让人误以为"连不上"。2026-09-25 在 CI 上就是这么被噎住的。
        match self.run(&create, COMMAND_TIMEOUT).await {
            Ok(_) => {
                self.remember_target(&target)?;
                Ok(())
            }
            Err(create_error) => Err(SyncError::Command(format!(
                "{connect_error}；建仓库也失败：{create_error}"
            ))),
        }
    }

    /// 当前这份连接记录还作数吗（marker 对得上，且那份 `repository.config` 还在）。
    fn connected_to_current_target(&self) -> bool {
        let target = self.current_target();
        self.config_path().exists()
            && std::fs::read_to_string(self.target_marker())
                .map(|seen| seen.trim() == target)
                .unwrap_or(false)
    }

    fn remember_target(&self, target: &str) -> Result<(), SyncError> {
        self.prepare_dirs()?;
        std::fs::write(self.target_marker(), target)
            .map_err(|e| SyncError::Command(format!("无法记下 kopia 连接目标: {e}")))
    }

    /// 连上仓库并列出快照——凭据、桶、仓库密码、读权限一次验完。
    pub(super) async fn check(&self) -> Result<String, SyncError> {
        // ⚠ 这里从前有一行 `remove_file(target_marker())`，注释说是"用户可能刚改过桶或
        //   prefix"—— 但 [`Self::connected_to_current_target`] 比的正是**当前配置算出来的
        //   target 字符串**，配置真改了它自然为假、`ensure_connected` 自然会去重连。
        //   那行唯一的实际效果是：每点一次「测试连接」都把连接记录作废一次，于是下一次
        //   真同步必然重新 `repository connect`，而那条命令**必须把 B2 的 app key 放进
        //   argv**（kopia 0.22 的 b2 provider 只认命令行参数，见 `kopia_args`）。argv 是
        //   同机任何进程都能读的（`/proc/<pid>/cmdline`、`ps auxww`、Windows 任务管理器的
        //   "命令行"列），所以那行等于**每测一次连接就把密钥在进程表里亮一次**。
        //   删掉它，验证力一点不损失：下面照样会真的跑一次 `snapshot list` 去连桶。
        self.ensure_connected().await?;
        let listed = self
            .run(&args::snapshot_list_args("kotori-check"), COMMAND_TIMEOUT)
            .await?;
        parse::parse_snapshots(&listed).map_err(SyncError::Command)?;
        Ok(match self.local_repository() {
            Some(path) => format!("本地仓库 {}", path.display()),
            None => format!(
                "仓库 {}（前缀 {}）",
                self.settings.bucket.trim(),
                args::repo_prefix(&self.settings)
            ),
        })
    }

    /// 这一款的存档快照（**不含**身份快照：那族靠 `kind=identity` 标签认，见
    /// `kopia_identity`）。`cloud_key` 在 kopia 那边就是 `game:` 标签的值。
    pub(super) async fn snapshots(
        &self,
        cloud_key: &str,
    ) -> Result<Vec<parse::Snapshot>, SyncError> {
        self.ensure_connected().await?;
        let listed = self
            .run(&args::snapshot_list_args(cloud_key), COMMAND_TIMEOUT)
            .await?;
        parse::parse_snapshots(&listed).map_err(SyncError::Command)
    }

    /// 我们自己的版本名，最旧在前。
    pub(super) async fn versions(&self, game_id: &str) -> Result<Vec<String>, SyncError> {
        Ok(self
            .version_infos(game_id)
            .await?
            .into_iter()
            .map(|version| version.name)
            .collect())
    }

    /// 这一款在云端的每一版：名字 + 多大 + 什么时候（最旧在前）。
    ///
    /// 与"列名字"是同一次 `snapshot list`（`startTime` 与 `stats.totalSize` 本来就在
    /// 那份 JSON 里），所以多带这两栏不多花一次调用。
    pub(super) async fn version_infos(
        &self,
        game_id: &str,
    ) -> Result<Vec<crate::sync::VersionInfo>, SyncError> {
        self.ensure_connected().await?;
        let listed = self
            .run(&args::snapshot_list_args(game_id), COMMAND_TIMEOUT)
            .await?;
        parse::parse_version_infos(&listed).map_err(SyncError::Command)
    }

    pub(super) async fn version_infos_strict(
        &self,
        game_id: &str,
        work_dir: &Path,
    ) -> Result<Vec<crate::sync::VersionInfo>, SyncError> {
        let scratch = self.fresh_read_cache(work_dir).await?;
        let mut argv = args::snapshot_list_args(game_id);
        argv.push("--no-retention".to_string());
        let listed = self
            .run_stdout(&argv, COMMAND_TIMEOUT, Some(&scratch.path().join("cache")))
            .await?;
        let text = std::str::from_utf8(&listed)
            .map_err(|e| SyncError::Command(format!("读不懂 kopia 的快照列表: {e}")))?;
        parse::parse_version_infos(text).map_err(SyncError::Command)
    }

    /// 云端有哪几款游戏：把仓库里所有我们自己的快照按 `game:` 标签归堆。
    ///
    /// 仓库是不透明的一大块，没有"每款游戏一个目录"可以列，所以这是唯一的问法。
    /// 一次调用就能问清（不像 rclone 要逐个目录数包），但**读身份卡**要另起进程
    /// （`kopia restore`），那是第 3 步的事。
    pub(super) async fn cloud_games(&self) -> Result<Vec<CloudGame>, SyncError> {
        self.ensure_connected().await?;
        let listed = self
            .run(&args::snapshot_list_all_args(), COMMAND_TIMEOUT)
            .await?;
        parse::parse_cloud_games(&listed).map_err(SyncError::Command)
    }

    pub(super) async fn send(
        &self,
        game_id: &str,
        stamp: &str,
        targets: &[SaveTarget],
        identity: Option<&PackIdentity>,
        work_dir: &Path,
        timeout: Duration,
    ) -> Result<PackReport, SyncError> {
        let payload = work_dir.join("payload");
        std::fs::create_dir_all(&payload)
            .map_err(|e| SyncError::Command(format!("无法创建 {}: {e}", payload.display())))?;
        let report = archive::materialize(&payload, targets, chrono::Utc::now(), identity)
            .map_err(|e| SyncError::Command(format!("打包失败: {e}")))?;

        report
            .require_complete(targets)
            .map_err(SyncError::Command)?;

        self.ensure_connected().await?;
        self.run(
            &args::snapshot_create_args(game_id, stamp, &payload.to_string_lossy()),
            timeout,
        )
        .await?;
        Ok(report)
    }

    pub(super) async fn fetch(
        &self,
        game_id: &str,
        stamp: &str,
        into: &Path,
        timeout: Duration,
    ) -> Result<Manifest, SyncError> {
        let snapshots = self.snapshots(game_id).await?;
        let Some(snapshot) = snapshots
            .iter()
            .find(|snapshot| snapshot.description == stamp)
        else {
            return Err(SyncError::Command(format!("kopia 仓库里没有版本 {stamp}")));
        };

        std::fs::create_dir_all(into)
            .map_err(|e| SyncError::Command(format!("无法创建 {}: {e}", into.display())))?;
        self.run(
            &args::restore_args(&snapshot.id, &into.to_string_lossy()),
            timeout,
        )
        .await?;
        archive::read_dir_manifest(into)
            .map_err(|e| SyncError::Command(format!("云端存档 {stamp} 读不出来: {e}")))
    }
}

/// `KOTORI_KOPIA_REPOSITORY`：本地目录仓库的注入点。
///
/// 它同时也是"这一次要不要 B2 凭据"的判据 —— 仓库落在本机目录上时，一个 B2
/// 密码都用不上（SC-08）。
pub(crate) fn local_repository_from_env() -> Option<PathBuf> {
    std::env::var_os("KOTORI_KOPIA_REPOSITORY")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// 报错与超时消息里给用户看的「这是 kopia 的哪一步」。
///
/// ⚠ 从前这两条消息拼的是 `argv[1]`，而它不是命令名：`args::restore_args` 的第二项是
/// **快照 id**（`["restore", id, into]`），于是恢复失败时用户看到的是
/// 「kopia 0a1b2c3d4e5f… 失败」—— 一串十六进制，既不知道是哪一步，也不知道该查什么。
/// 这里只认**固定前缀**那几对（`snapshot list` / `repository connect` …），
/// 认不出第二个词就退回 `argv[0]`。
fn command_label(argv: &[String]) -> String {
    // kopia 的子命令词：只有第二个词在这张表里，才把两个词都写上去。
    const SUBCOMMANDS: [&str; 8] = [
        "list", "restore", "delete", "connect", "create", "status", "verify", "index",
    ];
    let first = argv.first().map(String::as_str).unwrap_or("命令");
    let second = argv.get(1).map(String::as_str).unwrap_or_default();
    if SUBCOMMANDS.contains(&second) {
        format!("{first} {second}")
    } else {
        first.to_string()
    }
}

/// 凭据换过之后，把这个数据目录下的 kopia 连接记录作废。
///
/// `ensure_connected` 是靠一份 marker（`target.txt`）判断"还连着吗"的，而 **B2 凭据
/// 不在那份判断里**：换过 key 之后，`repository.config` 里存的还是旧凭据，下一次同步
/// 会接着用它 —— 用户看到的是"新 key 明明保存成功了，同步还在报旧凭据的错"
/// （BUG-21 的后半）。删掉 marker 就够了：下次会重新 `connect`，而 `connect` 会用
/// 新凭据重写那份 `repository.config`。
pub(crate) fn forget_connection() {
    let marker = crate::config::data_dir().join("kopia").join("target.txt");
    if marker.exists() && std::fs::remove_file(&marker).is_ok() {
        tracing::info!("凭据变了，作废 kopia 的连接记录：{}", marker.display());
    }
}

#[cfg(test)]
// ⚠ 这是**文件模块**(`index.rs` 这种),它的子模块默认要放在同名目录下
// (`index/`);测试就住在同一个目录里,用 `#[path]` 指过去 —— 比为了一个
// 测试文件专门建目录清楚。
#[path = "kopia_tests.rs"]
mod kopia_tests;
