//! 真正搬存档的那几个 RPC 与会话钩子：测试连接、立即同步、列版本、恢复，以及
//! 启动前取回和退出后上传。
//!
//! 与 `credentials.rs` 分开：这里每一次调用都会碰网络与用户的存档，所以每一条
//! 都必须自带"失败时说什么"。

use serde_json::{Value, json};

use crate::config::{SyncConfig, SyncEngine};
use crate::scale::ScaleEngine;
use crate::secrets::Keyring;
use crate::sync::archive;
use crate::sync::{baseline, decision, root_scope::RootScope};

use super::scope::ScopedVersion;
use super::{
    CHECK_TIMEOUT, Daemon, ExitUpload, GameOutcome, Refusal, SETTLE_DELAY, SkipReason, sync,
};

mod empty;
mod upload;
use upload::UploadMode;

/// 「恢复」自己的总上限：它要下载、解包、再铺回本机，比"点开看一眼"慢得多 ——
/// 网络卡住时用户不该无限等，而正常的一次恢复也绝不能被误杀（BUG-12）。
const RESTORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// 同步现在为什么跑不起来；一切就绪时是 `None`。
///
/// 顺序是"先问最根本的"：配置本身写错了吗 → 凭据在不在 → 当前引擎那个程序找得到吗。
/// 最后一步要分成两种说法，因为它们完全不同：**你填的位置不对**
/// （[`sync::misconfigured`]，用户明明填了 D 盘却被回一句"PATH 里找不到"是答非所问）
/// 和**根本没装**（那就该给出安装命令）。
///
/// `engine_binary` 是当前引擎那个可执行文件（找到了就是它的路径）。它只依赖参数，
/// 所以不用起 daemon 也能测。
pub(super) fn readiness_problem(
    settings: &SyncConfig,
    keyring: &Keyring,
    engine_binary: Option<&str>,
) -> Option<String> {
    sync::validate(settings)
        .err()
        .or_else(|| sync::validate_secrets(keyring, sync::needs_b2_credentials(settings)).err())
        .map(|error| error.to_string())
        .or_else(|| {
            let (configured, name) = match settings.engine {
                SyncEngine::Rclone => (&settings.rclone_binary, "rclone"),
                SyncEngine::Kopia => (&settings.kopia_binary, "kopia"),
            };
            sync::misconfigured(configured, name).or_else(|| {
                // 点明是哪一个 —— 两个引擎互为备选，用户很可能只装了一个。
                engine_binary.is_none().then(|| match settings.engine {
                    SyncEngine::Rclone => {
                        "找不到 rclone：在设置页填上它的位置（目录或完整路径都行），\
                         或者 Arch: sudo pacman -S rclone"
                            .to_string()
                    }
                    SyncEngine::Kopia => {
                        "找不到 kopia：在设置页填上它的位置（目录或完整路径都行），\
                         或者 Arch: sudo pacman -S archlinuxcn/kopia"
                            .to_string()
                    }
                })
            })
        })
}

impl Daemon {
    /// Check credentials, bucket and write access.
    ///
    /// 「测试连接」是个按钮,用户盯着它等 —— 所以它**必须**在有限时间内给出答案。
    /// 底下那三步(kopia 连桶、必要时建仓库、列一次快照)各自的上限是 300 秒的
    /// [`CHECK_TIMEOUT`] 之外的 [`crate::sync::runner::COMMAND_TIMEOUT`],叠起来能把
    /// 按钮灰着转十几分钟;界面那边只会显示一句"正在测试连接…",跟卡住没区别
    /// (用户 2026-09-18 报的"点了没反应")。这里给它一个**明显短于一次真实同步**的
    /// 总预算,到点如实说超时。
    pub(in crate::daemon) async fn rpc_sync_test(&self) -> Result<Value, String> {
        let settings = self.config.read().await.sync.clone();
        let runner = self.sync_runner(&settings)?;
        let remote = tokio::time::timeout(CHECK_TIMEOUT, runner.check())
            .await
            .map_err(|_| {
                format!(
                    "测试连接超过 {} 秒没有回应 —— 桶名/端点/凭据对不对?网络通不通?",
                    CHECK_TIMEOUT.as_secs()
                )
            })?
            .map_err(|e| e.to_string())?;
        Ok(json!({ "ok": true, "remote": remote }))
    }

    /// Sync now: recover an empty local save or upload, for one game or all configured games.
    pub(in crate::daemon) async fn rpc_sync_now(
        &self,
        game_id: Option<&str>,
    ) -> Result<Value, String> {
        let settings = self.config.read().await.sync.clone();
        let runner = self.sync_runner(&settings)?;

        let ids: Vec<String> = match game_id {
            Some(id) => vec![id.to_string()],
            None => self
                .config
                .read()
                .await
                .games
                .iter()
                .filter(|(_, game)| !game.save_paths.is_empty())
                .map(|(id, _)| id.clone())
                .collect(),
        };
        if ids.is_empty() {
            return Err("还没有任何游戏配置了存档位置".to_string());
        }

        let mut outcomes = Vec::with_capacity(ids.len());
        for id in ids {
            let (name, targets) = match self.sync_targets(&id).await {
                Ok(pair) => pair,
                Err(error) => {
                    let outcome = GameOutcome::failed(&id, &id, error);
                    self.sync.remember(&id, "上传", &outcome);
                    outcomes.push(outcome);
                    continue;
                }
            };
            let (action, outcome) = match archive::probe_local(&targets) {
                Ok(local) if local.empty => (
                    "取回",
                    self.sync_now_empty(&settings, &id, &name, &targets).await,
                ),
                Ok(_) => (
                    "上传",
                    self.upload_game(&runner, &settings, &id, &name, &targets, UploadMode::Manual)
                        .await,
                ),
                Err(error) => ("同步", GameOutcome::failed(&id, &name, error)),
            };
            self.sync.remember(&id, action, &outcome);
            outcomes.push(outcome);
        }

        Ok(json!({
            "ok": outcomes.iter().all(|o| o.ok),
            "games": outcomes,
        }))
    }

    /// The version packages the cloud holds for a game.
    ///
    /// 收的是**本机游戏 id**，但版本是按**云端落点**放的：第一次上传时身份一建，
    /// 落点就不再等于本机 id（kopia 那边落点就是身份 uuid），所以这里必须先把 id
    /// 解析成落点。从前直接把 id 当落点用，只有"这一款在云端正好落在同名目录里"
    /// 时才碰对地方 —— 那正是 rclone 上的巧合，而 kopia 上列出来永远是空的
    /// （PLATFORMS 2026-09-24 记的那条未定性现象）。
    pub(in crate::daemon) async fn rpc_sync_versions(
        &self,
        game_id: &str,
    ) -> Result<Value, String> {
        let settings = self.config.read().await.sync.clone();
        // 关着的时候直接说清楚：从前这里照样构造 runner、照样发远端调用，用户看到的
        // 是"等半天然后一个网络错误"，分不清是没开还是网不通（BUG-12）。
        if !settings.enabled {
            return Err("云同步未启用".to_string());
        }
        // 本机配置里有这一款时，按记下来的**云端落点**问：落点不一定等于本机 id ——
        // 第一次上传时身份一建，落点就不再等于 id（kopia 那边落点就是身份 uuid），
        // 从前直接拿 id 当落点用，kopia 上永远列不到（PLATFORMS 2026-09-24 那条
        // 未定性现象就是它）。配置里没有这一款时（"云端有、本机没有"的那类）保持
        // 老行为：把传进来的字符串当落点试一次，别把这条路堵死。
        let cloud_key = match self.cloud_key_of(game_id).await {
            Ok(key) => key,
            Err(_) => game_id.to_string(),
        };
        let runner = self.sync_runner(&settings)?;
        let versions = runner
            .packages(&cloud_key)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "versions": versions }))
    }

    /// 云端某一款有哪几版 —— 按**云端落点**（`cloud_dir`，也就是
    /// [`Self::rpc_sync_cloud_games`] 给的 `id`）列，不按本机 id。
    ///
    /// 这两件事在多数机器上恰好同名，于是[上面那条](Self::rpc_sync_versions)的错位
    /// 一直没显形；但"跟着对方目录走"的那台机器上它们不同名，而**云端有、本机没有**
    /// 的游戏根本不会出现在本机 id 里 —— 「云端存档」这一块要列的正是这些。
    pub(in crate::daemon) async fn rpc_sync_cloud_versions(
        &self,
        cloud_key: &str,
    ) -> Result<Value, String> {
        let settings = self.config.read().await.sync.clone();
        let runner = self.sync_runner(&settings)?;
        // 与「刷新云端清单」同样的理由给一个上限：点开一款是一次网络往返，用户盯着等。
        let versions = tokio::time::timeout(CHECK_TIMEOUT, runner.version_infos(cloud_key))
            .await
            .map_err(|_| {
                format!(
                    "列《{cloud_key}》的版本超过 {} 秒没有回应 —— 网络通不通?",
                    CHECK_TIMEOUT.as_secs()
                )
            })?
            .map_err(|e| e.to_string())?;
        // 一版三栏：名字（认人）、多大、什么时候 —— 界面直接用，不必再自己算。
        Ok(json!({ "versions": versions }))
    }

    /// 云端有哪几款游戏 —— **不限于本机有的**。
    ///
    /// 这是"两台机器互相看得见"的入口：从前只有已知 id 才能列版本，第二台机器于是
    /// 不知道云端有什么。界面上的「刷新云端清单」按的就是它。
    ///
    /// 与「测试连接」同样的理由给一个总上限：这是一个按钮，用户盯着它等；而 rclone
    /// 那条路是"列目录 + 每个目录再列一次"，云端的游戏越多，调用越多。
    pub(in crate::daemon) async fn rpc_sync_cloud_games(&self) -> Result<Value, String> {
        let settings = self.config.read().await.sync.clone();
        let runner = self.sync_runner(&settings)?;
        let games = tokio::time::timeout(CHECK_TIMEOUT, runner.cloud_games())
            .await
            .map_err(|_| {
                format!(
                    "列云端游戏超过 {} 秒没有回应 —— 网络通不通?云端的东西是不是太多了?",
                    CHECK_TIMEOUT.as_secs()
                )
            })?
            .map_err(|e| e.to_string())?;
        Ok(json!({ "games": games }))
    }

    /// 「保留本机（结束后上传）」那颗按钮（PLATFORMS.md §6.8 B ②）。
    ///
    /// **什么都不拉**：只把"本次允许上传"的牌子立起来（[`LaunchSync::allow_upload`]），
    /// 退出上传那道闸门（§6.6 闸门 b）随后就放行 —— 上传成功时基线自然变成"本机成为云端
    /// 最新"，下次比较收敛到 `Nothing`。
    ///
    /// ⚠ 这是**客户端替用户说出来的一句话**，所以它只做这一件事：不拉、不传、不动存档、
    /// 不动基线。牌子的生命周期（什么时候被撤）写在 [`LaunchSync`] 头上。
    pub(in crate::daemon) fn rpc_sync_allow_upload(&self, game_id: &str) -> Value {
        if !self.sync.launch_sync.allow_upload(game_id) {
            return json!({
                "ok": false, "settled": false, "error": "本局尚未确认云端存档，退出后不自动上传",
            });
        }
        tracing::info!("{game_id}: 用户在冲突弹窗里选了「保留本机」，本次允许退出后上传");
        json!({ "ok": true, "settled": true })
    }

    /// Put a game's saves back. Without `version`, the newest state wins.
    pub(in crate::daemon) async fn rpc_sync_restore(
        &self,
        game_id: &str,
        version: Option<&str>,
    ) -> Result<Value, String> {
        // A bad snapshot name is invalid input, not a sync failure: reject it
        // here, before anything runs, and as a JSON-RPC error.
        if let Some(version) = version
            && !sync::is_snapshot(version)
        {
            return Err(format!(
                "不是合法的版本名: {version}（形如 20260911T101500Z）"
            ));
        }

        let settings = self.config.read().await.sync.clone();
        let runner = self.sync_runner(&settings)?;
        let (name, targets) = self.sync_targets(game_id).await?;
        let cloud_id = self.cloud_id_of(game_id).await?;

        if version.is_none()
            && let Some(outcome) = self
                .restore_scoped_conflict(game_id, &name, &settings, &targets)
                .await?
        {
            return Ok(json!({ "ok": outcome.ok, "game": outcome }));
        }

        let cloud_key = self.cloud_key_of(game_id).await?;
        let outcome = tokio::time::timeout(
            RESTORE_TIMEOUT,
            runner.restore(
                game_id,
                &name,
                &cloud_key,
                &targets,
                cloud_id.as_deref(),
                version,
            ),
        )
        .await
        .map_err(|_| {
            format!(
                "恢复《{name}》超过 {} 分钟没有结束 —— 网络通不通?",
                RESTORE_TIMEOUT.as_secs() / 60
            )
        })?;
        self.sync.remember(game_id, "恢复", &outcome);
        // ⚠ 恢复**不动基线**（§6.7：那是整套设计的支点）。但**本机的内容值变了** ——
        // 刚铺下去的就是那一版包，所以顺手把登记簿里那一笔算准：横幅（§6.8 A）要显示
        // "本机 digest 前 8 位"，而恢复之后这一次算得出来（刚铺完，文件都在手上，
        // 而且这一趟本来就是用户按的、已经读了整个包）。⚠ 这里**不写基线**，一个字都不写。
        if outcome.ok
            && let Ok(digest) = archive::local_digest(&targets)
            && let Ok(mtime_ms) = archive::local_mtime_ms(&targets)
        {
            self.sync.digests.remember(game_id, &digest, mtime_ms);
        }
        Ok(json!({ "ok": outcome.ok, "game": outcome }))
    }

    // ⚠ 「启动前取回」那一整套（三方比较 → 该拉的才拉 → 先看再覆盖 → 基线 → 会话标记）
    // 从本文件搬去了 `sync_rpc/launch_sync.rs`：它自己就有一张判定表要逐格对齐
    // （PLATFORMS.md §6.3），与"真的搬存档"的几个 RPC 放一起会长到读不动。

    #[cfg(test)]
    pub(in crate::daemon) async fn sync_after_game_exit(&self, game_id: &str) -> ExitUpload {
        self.sync_after_session_exit(game_id, None).await
    }

    /// Upload after a game exits.
    ///
    /// Runs detached from the session watcher: an upload must never hold up the
    /// engine, and the daemon may be asked to shut down while it runs.
    ///
    /// ⚠ **返回"传了没有、为什么没传"是刻意的**（用户 2026-09-28 在 Windows 上实测
    /// "推出后没有自动上传"，而四条早退路里有一条**连日志都没有**）。从前返回 `()`，
    /// 于是"开关关着"与"引擎没装"在调用方眼里一模一样 —— 手动「立即同步」走的是另一个
    /// 函数、不受单款开关限制，用户看到的现象正是"手动能传、自动不传"，而没有任何一处
    /// 说得清原因。判据与文案只有一份：`exit_upload::exit_upload_gate`。
    pub(in crate::daemon) async fn sync_after_session_exit(
        &self,
        game_id: &str,
        session_id: Option<&str>,
    ) -> ExitUpload {
        // 先预留前台；后台也要避开游戏退出到运行环境刷完盘之间的窗口。
        let _foreground = self.background_sync.foreground().await;
        let _target = self.background_sync.target.read().await;
        let started = std::time::Instant::now();
        let (settings, name, targets) = match self.exit_upload_inputs(game_id, session_id).await {
            Ok(inputs) => inputs,
            Err(refusal) => {
                self.sync
                    .remember_note(game_id, "上传", true, &refusal.detail);
                return ExitUpload::Skipped(refusal);
            }
        };
        let runner = match self.sync_runner(&settings) {
            Ok(runner) => runner,
            Err(error) => {
                self.sync
                    .remember_note(game_id, "上传", false, error.clone());
                return ExitUpload::Failed(error);
            }
        };

        // Let wineserver finish flushing whatever the game just wrote.
        tokio::time::sleep(SETTLE_DELAY).await;
        if self
            .engine
            .list_sessions()
            .await
            .iter()
            .any(|session| session.game_id.as_deref() == Some(game_id))
        {
            let error = "游戏已经重新运行，跳过上一局的退出上传".to_string();
            self.sync
                .remember_note(game_id, "上传", false, error.clone());
            return ExitUpload::Failed(error);
        }

        let local_scope = match RootScope::from_targets(&targets) {
            Ok(scope) => scope,
            Err(error) => return ExitUpload::Failed(error),
        };
        let old = baseline::load(game_id);
        let mode = crate::daemon::index_download::ReadMode::Automatic;
        let view = match self.strict_index(&settings, mode).await {
            Ok(view) => view,
            Err(error) => {
                let error = format!("云端索引无法确认，已跳过退出上传：{error}");
                self.sync
                    .remember_note(game_id, "上传", false, error.clone());
                return ExitUpload::Failed(error);
            }
        };
        let local = match archive::probe_local(&targets) {
            Ok(local) => local,
            Err(error) => {
                self.sync.remember_note(game_id, "上传", false, &error);
                return ExitUpload::Failed(error);
            }
        };
        if local.empty {
            let detail = "本机没有存档文件，已跳过退出上传";
            self.sync.remember_note(game_id, "上传", true, detail);
            return ExitUpload::Skipped(Refusal {
                reason: SkipReason::NoSaveFiles,
                detail: detail.into(),
            });
        }
        let cloud_id = self.cloud_id_of(game_id).await.ok().flatten();
        let cloud =
            super::launch_cloud::CloudNow::from_index(view.index.as_ref(), cloud_id.as_deref());
        let mut upload_mode = UploadMode::Exit;
        if local_scope.is_some()
            || cloud.scope().is_some()
            || old.as_ref().is_some_and(|old| old.save_paths.is_some())
        {
            let fresh = self
                .read_launch_cloud(
                    game_id,
                    &settings,
                    crate::daemon::index_download::ReadMode::Force,
                )
                .await;
            upload_mode = UploadMode::ScopedExit {
                previous: match fresh.state() {
                    decision::CloudState::Known { stamp, .. } => Some(stamp.to_owned()),
                    _ => None,
                },
            };
            let digest = match archive::local_digest(&targets) {
                Ok(digest) => digest,
                Err(error) => {
                    self.sync.remember_note(game_id, "上传", false, &error);
                    return ExitUpload::Failed(error);
                }
            };
            let decision = decision::decide_scoped(
                &decision::LocalState {
                    mtime_ms: 0,
                    digest: Some(&digest),
                },
                local_scope.as_ref(),
                old.as_ref(),
                &fresh.state(),
                fresh.scope(),
            );
            let detail = match decision {
                decision::Decision::UploadLater => "",
                decision::Decision::Ask { .. }
                    if fresh.digest().is_some()
                        && self
                            .sync
                            .launch_sync
                            .scoped_conflicts
                            .upload_allowed(game_id, &fresh, &targets) =>
                {
                    ""
                }
                decision::Decision::Nothing | decision::Decision::AdoptBaseline { .. } => {
                    "本机与云端存档范围及内容一致，无需上传"
                }
                decision::Decision::NoSync { ref reason } => reason,
                _ => "本机与云端存档范围或内容已变化，请重新核对后同步",
            };
            if !detail.is_empty() {
                self.sync.remember_note(game_id, "上传", false, detail);
                return ExitUpload::Skipped(Refusal {
                    reason: SkipReason::LaunchSyncNotDone,
                    detail: detail.into(),
                });
            }
            if let decision::CloudState::Known {
                stamp,
                digest: Some(digest),
            } = fresh.state()
            {
                let result = async {
                    let id = cloud_id.as_deref().ok_or("本机未绑定云端存档")?;
                    let key = self.cloud_key_of(game_id).await?;
                    self.verify_scoped_version(
                        &runner,
                        &settings,
                        (&key, id),
                        ScopedVersion {
                            stamp,
                            digest,
                            scope: fresh.scope(),
                        },
                    )
                    .await
                }
                .await;
                if let Err(error) = result {
                    self.sync.remember_note(game_id, "上传", false, &error);
                    return ExitUpload::Failed(error);
                }
            }
        }

        let outcome = self
            .upload_game(&runner, &settings, game_id, &name, &targets, upload_mode)
            .await;
        self.sync.remember(game_id, "上传", &outcome);
        if outcome.ok {
            tracing::info!(
                "{game_id}: 退出后已同步存档（全程 {:?}）",
                started.elapsed()
            );
            ExitUpload::Uploaded
        } else {
            ExitUpload::Failed(outcome.error.unwrap_or_else(|| "上传没有成功".to_string()))
        }
    }
}
