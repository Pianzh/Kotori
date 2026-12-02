//! The requests about the daemon's own state rather than about a game: its
//! status, the wine prefix it would use, reloading the config from disk,以及
//! **配置放在哪儿**(设置页那只"切到便携 / 切到默认"的按钮)。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::*;

pub(super) struct UiRevisions {
    instance: uuid::Uuid,
    pub(super) config: AtomicU64,
    pub(super) index: AtomicU64,
}

impl Default for UiRevisions {
    fn default() -> Self {
        Self {
            instance: uuid::Uuid::new_v4(),
            config: AtomicU64::new(0),
            index: AtomicU64::new(0),
        }
    }
}

/// 这台机器上"配置能从哪儿来"的两个地点。
///
/// 用户 2026-09-19 定的规矩:只有这两个,不做自定义路径(见 `config::config_path`)。
/// 便携安装把 `config.toml` 放在 `kotori.exe` 旁边,配置就跟着程序走;否则落在平台
/// 默认目录。启动时**便携优先**,所以两处都有时用户可能分不清哪份在生效 —— 设置页
/// 那只按钮就是把这件事摆到明面上、并且允许换。
pub(super) struct ConfigSources {
    /// 二进制同目录那个 `config.toml`;取不出自己的位置时是 `None`。
    portable: Option<PathBuf>,
    default: PathBuf,
}

impl ConfigSources {
    /// 真机:按二进制位置与平台默认目录探测。
    pub(super) fn detect() -> Self {
        Self {
            portable: crate::config::portable_config_path(),
            default: crate::config::default_config_path(),
        }
    }

    /// 显式给两个地点(测试注入临时目录用)。
    #[cfg(test)]
    pub(super) fn at(portable: Option<PathBuf>, default: PathBuf) -> Self {
        Self { portable, default }
    }

    /// 切到其中一个地点:得到目标路径,或者一句"为什么不行"。
    pub(super) fn target(&self, portable: bool) -> Result<PathBuf, String> {
        if crate::config::config_path_is_pinned() {
            return Err(
                "这台机器的配置路径由环境变量 KOTORI_CONFIG 指定，切换来源不会生效".to_string(),
            );
        }
        if portable {
            self.portable
                .clone()
                .ok_or_else(|| "取不到 kotori 自己的位置，没法把配置放到它旁边".to_string())
        } else {
            Ok(self.default.clone())
        }
    }
}

impl Daemon {
    pub(super) async fn is_portable_source(&self) -> bool {
        !crate::config::config_path_is_pinned()
            && self.config_sources.portable.as_ref() == Some(&*self.config_path.read().await)
    }

    pub(super) async fn rpc_status(&self) -> Result<Value, String> {
        let (games, background_auto_sync, config_revision, wine_prefix, gamescope_path) = {
            let config = self.config.read().await;
            (
                config.games.len(),
                config.sync.background_auto_sync,
                self.ui_revisions.config.load(Ordering::Relaxed),
                config.wine.prefix.clone(),
                config.launch.gamescope_path.clone(),
            )
        };
        let sessions = self.engine.list_sessions().await;
        Ok(json!({
            "running": true,
            "protocol_revision": crate::rpc::PROTOCOL_REVISION,
            "ui_revisions": {
                "instance": self.ui_revisions.instance.to_string(),
                "config": config_revision,
                "sync": self.sync.ui_revision.load(Ordering::Relaxed),
                "index": self.ui_revisions.index.load(Ordering::Relaxed),
            },
            "sync_busy": self.background_sync.is_busy(),
            "games": games,
            "wine_prefix": wine_prefix,
            "gamescope_path": gamescope_path,
            "background_auto_sync": background_auto_sync,
            "background_sync": self.background_sync.status(),
            // 实际生效的那份配置(二进制同目录优先,见 `config::config_path`),
            // `kotori status` 打印整个回包,用户由此知道配置与日志在哪。
            "config_path": self.config_path.read().await.display().to_string(),
            // 设置页据此算出"现在用的是哪一份"并把按钮摆对。
            "config_portable_path": self.config_sources.portable.as_ref().map(|p| p.display().to_string()),
            "config_pinned": crate::config::config_path_is_pinned(),
            "sessions": sessions
                .iter()
                .map(|s| json!({
                    "session_id": s.session_id,
                    "game_id": s.game_id,
                    "gamescope_pid": s.gamescope_pid,
                    "process_name": s.process_name,
                    "watch_only": s.watch_only,
                    "waiting_for_game": s.custom.as_ref().is_some_and(|custom| custom.pending()),
                    "elapsed_secs": s.started_at.elapsed().as_secs(),
                }))
                .collect::<Vec<_>>(),
        }))
    }

    /// 「切到便携配置 / 切到默认配置」。
    ///
    /// 内存里那份配置**不动**(内容本来就是同一份),变的只有"以后存到哪":新地点先
    /// 落一份当前内容,再把被留下的便携那份改名让路(切到默认目录时必须 —— 别的
    /// 都白搭,启动时便携优先)。**不需要重启**:daemon 是唯一写者,它记住的就是新
    /// 路径(见 `Daemon::config_path`)。
    pub(super) async fn rpc_config_set_source(&self, portable: bool) -> Result<Value, String> {
        let target = self.config_sources.target(portable)?;
        let current = self.config_path.read().await.clone();
        if current == target {
            return Ok(json!({
                "config_path": target.display().to_string(),
                "changed": false,
            }));
        }

        // 凭据先搬,再切配置。顺序是有理由的:搬凭据更容易失败(磁盘、权限),
        // 而它失败时**配置还没动** —— 宁可什么都不切,也不要留下"配置去了便携
        // 目录、凭据还在老地方"这种半截状态,那正是 BUG-27 的样子。
        let credentials = self
            .sync
            .prepare_credential_relocation(&target, portable)
            .map_err(|e| format!("切换配置来源失败: {e}"))?;

        let mut config = self.config.write().await;
        let mut candidate = config.clone();
        candidate.sync.credential_storage = self.sync.keyring().storage();
        // 离开便携地点时,那份旧文件必须让路(改名,不删)。
        let disable_current = !portable;
        let moved = crate::config::relocate_config(&current, &target, &candidate, disable_current)
            .map_err(|e| format!("切换配置来源失败: {e}"))?;
        self.sync.commit_credential_relocation(credentials);
        *config = candidate;
        *self.config_path.write().await = target.clone();
        self.ui_revisions.config.fetch_add(1, Ordering::Relaxed);

        tracing::info!(
            "配置来源已切换: {} → {}{}",
            current.display(),
            target.display(),
            moved
                .as_ref()
                .map(|path| format!("(旧文件改名为 {})", path.display()))
                .unwrap_or_default()
        );
        Ok(json!({
            "config_path": target.display().to_string(),
            "changed": true,
            "moved": moved.map(|path| path.display().to_string()),
            "portable": portable,
        }))
    }

    /// Which wine prefix would be used, and what was found on this machine.
    /// `env.report`:设置页那一组「环境检查」(用户 2026-09-13:检查只在 GUI 里)。
    ///
    /// 用户点开设置页时问一次 —— 探测会真去跑外部程序(`--version`、portal 代理、
    /// 密钥环问一次),不适合跟 `daemon.status` 一起每 3 秒轮询。
    pub(super) async fn rpc_env_report(&self) -> Result<Value, String> {
        // 拿一份快照就够了：探测要跑好几秒，别一直占着配置的读锁。
        let (settings, launch, wine) = {
            let config = self.config.read().await;
            (
                config.sync.clone(),
                config.launch.clone(),
                config.wine.clone(),
            )
        };
        let report = crate::platform::report(&settings, &launch, &wine).await;
        serde_json::to_value(&report).map_err(|e| e.to_string())
    }

    #[cfg(unix)]
    pub(super) async fn rpc_gamescope_status(&self) -> Result<Value, String> {
        let config = self.config.read().await;
        Ok(json!({ "path": config.launch.gamescope_path }))
    }

    /// Set an explicit gamescope location, or clear it to resume auto-discovery.
    #[cfg(unix)]
    pub(super) async fn rpc_set_gamescope_path(&self, value: &Value) -> Result<Value, String> {
        let path = match value {
            Value::Null => None,
            Value::String(text) if text.trim().is_empty() => None,
            Value::String(text) => {
                let path = PathBuf::from(text.trim());
                if !path.is_absolute() {
                    return Err("请填写 gamescope 可执行文件或所在目录的绝对路径".into());
                }
                if crate::util::gamescope::locate_custom(&path).is_none() {
                    return Err(format!("此处找不到可执行的 gamescope：{}", path.display()));
                }
                Some(path)
            }
            _ => return Err("path 必须是路径字符串或 null".into()),
        };
        self.mutate_config(|config| {
            config.launch.gamescope_path = path;
            Ok(json!({ "path": config.launch.gamescope_path }))
        })
        .await
    }

    /// 「从正在运行的进程里挑」:能挑的进程一览。
    ///
    /// 两个入口共用(详情页的「跟当前这一局」与添加游戏页的「从运行中的进程添加」),
    /// 所以列表**刻意短**:只列那些看着像游戏的(见 [`crate::process::Pickable`])。
    /// 界面上还会按搜索词再过滤一遍 —— 过滤在客户端做,每敲一个字不必来问一次。
    pub(super) async fn rpc_process_list(&self) -> Result<Value, String> {
        /// 上限只是防御:候选再多也不该把一条 IPC 回包撑爆。
        const MOST: usize = 500;
        let processes: Vec<Value> = crate::process::pickable_processes()
            .into_iter()
            .take(MOST)
            .map(|process| {
                json!({
                    "pid": process.pid,
                    "name": process.name,
                    "title": process.title,
                    "exe": process.exe,
                })
            })
            .collect();
        Ok(json!({ "processes": processes }))
    }

    pub(super) async fn rpc_wine_status(&self) -> Result<Value, String> {
        // 快照同上：`detect_prefixes` 要跑外部程序（几秒），而这里一个字都不改配置 ——
        // 拿着一把只读锁去等它，只会把要写配置的请求白白堵在后面。
        let config = self.config.read().await.clone();
        let detected = crate::wine::detect_prefixes(Path::new(""));
        Ok(json!({
            "configured": config.wine.prefix,
            "default": crate::wine::default_prefix(),
            "environment": std::env::var("WINEPREFIX").ok(),
            "detected": detected,
        }))
    }

    /// Set (or clear, with `null`) the machine-wide wine prefix.
    pub(super) async fn rpc_set_wine_prefix(&self, value: Value) -> Result<Value, String> {
        let prefix: Option<PathBuf> = match value {
            Value::Null => None,
            Value::String(text) if text.trim().is_empty() => None,
            Value::String(text) => {
                let path = PathBuf::from(text.trim());
                // ⚠ 必须是**完整路径**（BB-03）：这一栏会变成 `WINEPREFIX`，而环境变量的
                // 相对路径是按**启动进程的工作目录**解析的 —— 那个目录是游戏根目录、或是
                // daemon 的 cwd，两者都可能变。写相对路径的人以为自己指了"旁边那个
                // prefix"，实际指到哪取决于谁在什么时候拉起 wine。
                if !path.is_absolute() {
                    return Err(format!(
                        "prefix 要写完整路径（从 / 或盘符开始）: {} —— 相对路径会随工作目录变",
                        path.display()
                    ));
                }
                // `..` 同理：即使拼出来是绝对的，也可能从句子里穿出去。同族的
                // `sync.set_settings` 早就拒了（"prefix 里不能有 .."），这里补上。
                if path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!("prefix 里不能有 ..: {}", path.display()));
                }
                // Accept a prefix that exists (must look like one) or a path
                // that does not exist yet (wine will populate it), but reject a
                // directory that clearly is not a prefix.
                if path.exists() && !path.join("drive_c").is_dir() {
                    return Err(format!(
                        "这不是一个 wine prefix（缺少 drive_c）: {}",
                        path.display()
                    ));
                }
                Some(path)
            }
            _ => return Err("prefix 必须是路径字符串或 null".to_string()),
        };

        self.mutate_config(|config| {
            config.wine.prefix = prefix.clone();
            tracing::info!("wine prefix set to {:?}", prefix);
            Ok(json!({ "prefix": prefix }))
        })
        .await
    }

    pub(super) async fn rpc_reload_config(&self) -> Result<Value, String> {
        let path = self.config_path.read().await.clone();
        let new_config = crate::config::load_at(&path).map_err(|e| e.to_string())?;
        // ⚠ socket 路径**不能热改**:客户端每次都从磁盘重算路径去连,而守护进程已经绑着
        // 旧的 —— 一改就全体失联,连 `reload` 自己也发不出去(它得先连上才能发请求),
        // 用户只能手改文件或杀进程。所以这里当场拒绝,而不是让它静默失联。
        {
            let current = self.config.read().await;
            if current.sync.credential_storage != new_config.sync.credential_storage {
                return Err(
                    "凭据存放方式不能通过重读配置切换，请恢复该字段后在云同步设置里迁移凭据".into(),
                );
            }
            let old = crate::config::resolve_socket(&current);
            let new = crate::config::resolve_socket(&new_config);
            if old != new {
                return Err(format!(
                    "socket 路径不能热改（{} → {}），改了要重启守护进程",
                    old.display(),
                    new.display()
                ));
            }
        }
        let mut config = self.config.write().await;
        *config = new_config;
        self.ui_revisions.config.fetch_add(1, Ordering::Relaxed);
        // CLI 要报"重读进来多少款"：从前这里只回 `success`，`kotori reload` 于是
        // 永远印 0 款（BUG-11），用户会以为手改的配置没生效。
        let games = config.games.len();
        tracing::info!("configuration reloaded");
        Ok(json!({ "success": true, "games": games }))
    }
}
