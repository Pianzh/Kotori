//! **退出后自动上传**为什么没跑 —— 一份能问出确切答案的东西。
//!
//! 这条路的入口只有一个：会话的 `Ended` 事件（见 `daemon::spawn_sync_events`），而它在
//! 碰到网络之前要过五道闸门：总开关、这一款的开关、存档位置、引擎程序，以及
//! **"本次启动前真的跟云端对上过账"**（PLATFORMS.md §6.6 闸门 b）。
//!
//! ⚠ **为什么单独一个文件、为什么返回"原因"而不是什么都不返回**（用户 2026-09-28 在
//! Windows 上实测："推出后没有自动上传，需要手动上传"，四条早退路里有一条**连日志都
//! 没有**）：
//!
//! * 从前退出上传返回 `()`，于是"开关关着"与
//!   "引擎没装"在调用方眼里**一模一样**。手动「立即同步」走的是另一个函数、不受单款
//!   开关限制，所以用户看到的现象正是"手动能传、自动不传"—— 而没有任何一处说得清原因。
//! * 更要命的是**测试写不出来**：单测夹具里没有 kopia/rclone 二进制，那个函数**必然**
//!   在"引擎没装"那里掉头。于是"开关关着时不该上传"这条测试即使写了，也会因为**错误的
//!   理由**变绿 —— 它根本没走到开关那一关。`exit_upload_gate` 是纯函数（只看配置与
//!   那块牌子，不碰引擎、不碰云端），就是为了让这几道闸门**各自**能被单独问出确切答案。
//!
//! 判据与文案都只在这里一份：`sync.status` 报的是同一个 [`SkipReason`]，日志说的也是它。

use super::{Daemon, SaveTarget, SyncConfig};
use crate::config::{Config, SavePathKind};
use crate::wine::SaveRoot;

/// 退出后自动上传没跑的原因。
///
/// 每个变体对应**一件用户能做的事**：这是"为什么界面不传、也不说是哪一步"的那份答案。
/// 顺序按闸门实际问的先后排。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum SkipReason {
    /// 云同步总开关关着（`[sync] enabled = false`）。
    SyncOff,
    /// 这一款的「参与云同步」关着（`GameConfig::sync_enabled`）。
    ///
    /// ⚠ 启动前那一问里选「关掉这一款的同步」会**把它持久化**（`sync_rpc/selfcheck.rs`），
    /// 所以这个状态常常是用户自己点过一次弹窗留下的，界面上看不出因果。
    PerGameOff,
    /// 这一款还没填存档位置。
    NoSavePaths,
    /// 所有已登记位置都没有可上传的文件。
    NoSaveFiles,
    /// 存档位置配了，但**这一刻解析不出来**（盘没插、挂载丢了）。
    LocationsUnresolved,
    /// 这局实际使用的 Windows 存档根和当前配置已不同。
    SaveRootChanged,
    /// 配置里根本没有这一款（`Ended` 事件与配置对不上）。
    UnknownGame,
    /// 本次启动前**没能**跟云端对上账（PLATFORMS.md §6.6 闸门 b）。
    ///
    /// 三种来源同一种后果：读不到云端索引（`NoSync`）、要问用户的那一问还悬着（`Ask`）、
    /// 或者该覆盖本机却没覆盖成（取回失败/被拒）。它们的共同点是"这一刻我们不知道本机
    /// 与云端到底谁是谁" —— 那就**不许**拿本机这一版去盖云端（§6.6 的原话：
    /// "只有这次启动真的跟云端对上过账才允许退出时自动上传"）。
    ///
    /// 判据是 [`exit_upload_gate`] 的第三个参数：那块牌子由启动前那条路立起来
    /// （`sync_rpc/launch_sync.rs` 的 `LaunchSync`，生命周期写在它头上）。
    LaunchSyncNotDone,
}

impl SkipReason {
    /// 机器可读的那一份，进 `sync.status`。
    pub(in crate::daemon) fn code(self) -> &'static str {
        match self {
            Self::SyncOff => "sync_off",
            Self::PerGameOff => "per_game_off",
            Self::NoSavePaths => "no_save_paths",
            Self::NoSaveFiles => "no_save_files",
            Self::LocationsUnresolved => "locations_unresolved",
            Self::SaveRootChanged => "save_root_changed",
            Self::UnknownGame => "unknown_game",
            Self::LaunchSyncNotDone => "launch_sync_not_done",
        }
    }
}

/// 一次拒绝：原因是**枚举**（可比对），话是**给人看的**（进日志与界面）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::daemon) struct Refusal {
    pub reason: SkipReason,
    pub detail: String,
}

impl Refusal {
    fn new(reason: SkipReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

/// 退出后自动上传的结果。
///
/// `Uploaded` / `Skipped` / `Failed` 三分是刻意的：**"没上传"有两种完全不同的含义** ——
/// 用户自己关掉了（不是错），和它压根没传成（是错）。合成一个 `()` 就分不出来了。
#[derive(Debug)]
pub(in crate::daemon) enum ExitUpload {
    /// 传完了。
    Uploaded,
    /// 没传，**而且是有原因的没传**。
    Skipped(Refusal),
    /// 想传，没传成（引擎没装、网络坏、引擎报错）。
    Failed(String),
}

impl Daemon {
    pub(in crate::daemon) fn remember_launch_save_root(&self, session_id: &str, root: SaveRoot) {
        self.sync
            .launch_save_roots
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), root);
    }

    pub(in crate::daemon) async fn discard_launch_save_root(&self, session_id: &str) {
        // 自定义启动可能在 game.launch 返回前就失败或取消，等登记完成再移除。
        let _foreground = self.background_sync.foreground().await;
        let _ = self.take_launch_save_root(session_id);
    }

    fn take_launch_save_root(&self, session_id: &str) -> Option<SaveRoot> {
        self.sync
            .launch_save_roots
            .lock()
            .unwrap()
            .remove(session_id)
    }

    pub(super) async fn exit_upload_inputs(
        &self,
        game_id: &str,
        session_id: Option<&str>,
    ) -> Result<(SyncConfig, String, Vec<SaveTarget>), Refusal> {
        // game.launch 和退出上传共用 foreground 锁。即使进程立刻退出，这里也会在登记之后读取。
        let launched = session_id.and_then(|id| self.take_launch_save_root(id));
        let config = self.config.read().await;
        let settings =
            exit_upload_gate(game_id, &config, self.sync.launch_sync.is_settled(game_id))?;
        let game = &config.games[game_id];
        let (current_root, _) = SaveRoot::for_platform(game, &config);
        if launched.as_ref().is_some_and(|root| *root != current_root)
            && game
                .save_paths
                .iter()
                .any(|save| save.kind == SavePathKind::Windows)
        {
            return Err(Refusal::new(
                SkipReason::SaveRootChanged,
                format!(
                    "《{}》本局使用的存档根与当前配置不同，已暂停退出自动上传",
                    game.name
                ),
            ));
        }
        let targets =
            crate::sync::targets_with_root(game, launched.as_ref().unwrap_or(&current_root))
                .map_err(|error| Refusal::new(SkipReason::LocationsUnresolved, error))?;
        Ok((settings, game.name.clone(), targets))
    }
}

/// 退出后上传在**碰网络之前**要过的那几道闸门；过了就把该用的设置交出去。
///
/// 纯函数：只看 [`Config`] 与调用方递进来的那块牌子（`launch_sync_settled`），不碰引擎、
/// 不碰云端、不读密钥环。所以每一道闸门都能在单测里单独问出答案（`tests/exit_upload.rs`），
/// 而 [`crate::daemon::Daemon::sync_after_session_exit`] 与 `sync.status` 报的是同一个
/// [`SkipReason`] —— 界面说的和日志说的因此不会分叉。
///
/// ⚠ **那块牌子为什么是参数、不是自己去读**（§6.6 闸门 b）：它是**会话里**的事
/// （"这一次启动对过账了没有"），住在 `SyncState` 上；纯函数一读它就不再是纯的，
/// 而这个函数的全部价值就是"不碰引擎也能被单测问出确切答案"（用户 2026-09-28 那次
/// 排查的根因就是它从前不可问）。调用方把 `LaunchSync::is_settled` 的结果递进来，
/// 于是"牌子立没立"与"配置挡没挡"两件事各自都能被单独测。
pub(in crate::daemon) fn exit_upload_gate(
    game_id: &str,
    config: &Config,
    launch_sync_settled: bool,
) -> Result<SyncConfig, Refusal> {
    if !config.sync.enabled {
        return Err(Refusal::new(
            SkipReason::SyncOff,
            "云同步总开关关着（设置页「连接与保留」）",
        ));
    }
    // ⚠ 顺序刻意与过去的退出上传一致：先是
    //   这一款的开关，再是存档位置。换人读日志时，"报了存档位置没填"却"开关其实是关着的"
    //   那才是真的误导。
    let Some(game) = config.games.get(game_id) else {
        return Err(Refusal::new(
            SkipReason::UnknownGame,
            format!("配置中找不到游戏: {game_id}"),
        ));
    };
    // 这一款的开关关着 ⇒ **不自动上传**（手动「立即同步」不受限制）。
    if !game.sync_enabled {
        return Err(Refusal::new(
            SkipReason::PerGameOff,
            format!("《{}》这一款的云同步开关关着", game.name),
        ));
    }
    if game.save_paths.is_empty() {
        return Err(Refusal::new(
            SkipReason::NoSavePaths,
            format!("《{}》还没有配置存档位置", game.name),
        ));
    }
    // §6.6 闸门 b：**本次启动前真的跟云端对上过账**才允许退出时自动上传。
    //
    // ⚠ 放在最后问：前面那几条是"用户现在就能去改的配置"，这一条是"这一次启动的状态"。
    //   两样都不满足时先说配置那条 —— 它能直接指出下一步该动哪里。
    if !launch_sync_settled {
        return Err(Refusal::new(
            SkipReason::LaunchSyncNotDone,
            format!(
                "《{}》这次启动前没能跟云端对上账（没读到索引、要你回答的那个冲突还没处理、\
                 或者该取回的没取成），退出后不自动上传 —— 从 kotori 点一次「启动」，\
                 或者在单游戏页按「立即同步」手动传一次",
                game.name
            ),
        ));
    }
    Ok(config.sync.clone())
}
