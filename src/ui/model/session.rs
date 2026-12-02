//! 与守护进程的连接:自动重连的次数上限，以及 `daemon.status` 报回来的
//! 一条活动会话。
//!
//! 只有这几个数字和那个小结构体 —— 它们回答「连没连上、连上之后谁在跑」,和游戏 /
//! 云同步那些状态没有关系,也不需要从 `super` 取任何东西。

/// 自动重试上限；设置页「启动服务」会重置计数。
pub(in crate::ui) const MAX_AUTO_RETRIES: u32 = 5;

/// A live session, as reported by `daemon.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub watch_only: bool,
    pub waiting_for_game: bool,
}
