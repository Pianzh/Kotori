//! Cloud save sync (Phase 2).
//!
//! Design decisions (see HANDOVER.md ADR-010 / ADR-012):
//!   * **rclone** is the transfer engine, not kopia: it moves bytes to B2, and
//!     without a crypt layer the saves live in the bucket as plain files that
//!     can be recovered with any S3 tool — no kopia, no kotori, not even rclone.
//!   * **One package per version** (`<game_id>/<stamp>.zip`, see [`archive`]):
//!     every version is a complete point-in-time image of every save location, so
//!     "go back one version" is "lay that package down", not "un-pick a diff".
//!   * Retention is a *sliding window of packages*, and it is **off by default**
//!     (`keep_versions = 0` keeps everything). Pruning only ever deletes old
//!     packages in the cloud; local saves are never touched.
//!   * The automatic pre-launch pull only ever takes files that are *newer* in
//!     the cloud ([`archive::Merge::Newer`]). This used to be `rclone --update`;
//!     with packages it is our own merge code, and that is the one invariant that
//!     must not break (ADR-012).
//!
//! This module builds and parses rclone invocations; it does not depend on
//! rclone being installed, which keeps it unit-testable.
//!
//! 文件分工：本文件只留模块级文档、常量、[`SyncError`] 与子模块转发；每个功能的
//! 完整生命周期各占一个文件——
//!   * `validate`：动手之前先判定"能不能开始"（设置与凭据）；
//!   * `remote_paths`：东西放在哪个远端目录、存档位置叫什么名字；
//!   * `snapshots`：版本包怎么命名、怎么识别、保留窗口怎么算；
//!   * `archive`：一个包怎么打、怎么解、哪些文件该覆盖（纯本地，可单测）；
//!   * `rclone_args`：一次 rclone 调用该带哪些参数；
//!   * `rclone_env`：凭据怎么交给子进程，以及 rclone 可执行文件在哪；
//!   * `save_targets`：配置里的存档位置落到这台机器的哪个目录；
//!   * `baseline`：我认账的云端那一版（每个游戏一份，只在本地，读写都在这一个文件里）；
//!   * `decision`：「谁新谁旧」的纯函数判定（不读盘 —— 所以判定表能被表驱动地测）。

/// Remote name synthesised through rclone's environment configuration.
pub const REMOTE: &str = "kotori";

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("云同步未启用")]
    NotEnabled,
    #[error("云同步配置不完整: {0}")]
    Config(String),
    #[error("{engine} 未安装或不可执行: {detail}")]
    EngineMissing {
        engine: &'static str,
        detail: String,
    },
    #[error("{0}")]
    Command(String),
}

pub mod archive;
pub mod cloud;
pub mod digest_cache;
pub mod engine;
pub mod executables;
pub mod fingerprint;
pub mod index;
pub mod index_cache;
pub mod matching;
pub mod pairing;
pub mod root_scope;
pub mod runner;
pub mod selfcheck;
pub mod signature;
pub mod versions;

/// Suffix of a version package in the bucket.
pub const PACKAGE_SUFFIX: &str = ".zip";

/// Path that makes rclone ignore every config file. Windows spells it `NUL`,
/// and getting this wrong would silently make rclone read the user's own
/// `rclone.conf` — on a dual-boot machine with different settings per OS.
pub const fn null_config_path() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

// ⚠ 这两个模块从第 6 步起**真的有人用了**（`daemon::sync_rpc::launch_sync`）：基线是
// 启动前判定与退出上传共用的账本，判定是那一层唯一的判据来源。所以它们对 crate 内可见，
// 但**不必**对外可见（`sync` 这一层给外部的名字，见下面那一串 `pub use`）。
pub(crate) mod baseline;
pub(crate) mod decision;
mod rclone_args;
mod rclone_env;
mod remote_paths;
pub(crate) mod root_whitelist;
mod save_targets;
mod scratch;
mod snapshots;
#[cfg(test)]
mod testing;
mod validate;

// 对外只做转发：这些名字原来就定义在 `sync` 下，`crate::sync::X` 这个路径
// （daemon、UI、tests/ipc_e2e.rs 都在用）必须一字不变。
pub use executables::{find_kopia, find_rclone, misconfigured};
pub use rclone_args::list_json_args;
pub use rclone_args::{cat_args, copyto_args, deletefile_args, list_dirs_args, list_files_args};
pub use rclone_env::rclone_env;
pub use remote_paths::{
    game_remote, index_delta_path, index_log_path, index_main_path, package_remote, parent_dir,
    remote_root, save_key,
};
pub use root_whitelist::enumerate_root_save_rule;
pub(crate) use save_targets::targets_with_root;
pub use save_targets::{SaveTarget, targets};
// `stamp_time` 也带出去：横幅要判"本机缓存的那份索引过期了没有"（§6.8 A 第 2 条），
// 而"过期"是拿缓存自己的 `cached_at` 与本机时钟比出来的 —— 解析那一个时间戳只有
// `snapshots` 一个地方会做（见 `describe_stamp` 旁边那段"解析必须与机器无关"）。
pub use snapshots::{describe_stamp, is_snapshot, prune_plan, stamp_time, version_stamp};
pub use validate::{needs_b2_credentials, validate, validate_endpoint, validate_secrets};
pub use versions::VersionInfo;
