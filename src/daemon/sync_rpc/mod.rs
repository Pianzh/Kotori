//! `sync.*` RPCs and the session hooks that drive save sync.
//!
//! Kept out of `daemon/mod.rs` because it is a self-contained concern: the
//! daemon owns the config and the keyring, and everything here is either a
//! request from a client or a reaction to a session event.
//!
//! Two rules the code below is careful about (ADR-010):
//!   * **a secret is never echoed back.** `sync.status` reports *which* secrets
//!     exist and how the user can read them without kotori; it never returns a
//!     value, not even to the local UI.
//!   * **sync never blocks a game.** The pre-launch pull has a deadline and its
//!     failure is reported, not raised: the user asked to play, not to sync.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Daemon;
use crate::config::{CredentialStorage, SyncConfig, SyncEngine};
use crate::secrets::{Keyring, SecretKey};
use crate::sync::{
    self, SaveTarget,
    runner::{CHECK_TIMEOUT, GameOutcome, PULL_TIMEOUT, Runner, SETTLE_DELAY},
};

/// Ceiling for the sliding window. A typo here decides how much history is
/// deleted, so the range is deliberately small and explicit.
pub const MAX_KEEP_VERSIONS: u32 = 100;

/// 由加密文件路径推出同目录的明文文件路径。`KOTORI_SECRETS_FILE` 的语义就是
/// "两个凭据文件都放这个目录"(见 `config::paths`),测试里用它给临时目录配对。
#[cfg(test)]
fn plain_sibling(secrets_path: &std::path::Path) -> std::path::PathBuf {
    secrets_path
        .parent()
        .map(|dir| dir.join("credentials.json"))
        .unwrap_or_else(|| std::path::PathBuf::from("credentials.json"))
}

/// Keyring handle plus the last result per game, for the settings page.
pub(super) struct SyncState {
    keyring: Mutex<Keyring>,
    /// 凭据落点。**会变**:设置页那只「切到便携 / 切到默认」一按下去,配置去了
    /// 新目录,凭据也得跟过去(见 [`Self::relocate_credentials`],BUG-27)。
    paths: Mutex<CredentialPaths>,
    records: Mutex<HashMap<String, SyncRecord>>,
    pub(super) ui_revision: std::sync::atomic::AtomicU64,
    /// 「本次启动前跟云端对上过账」的账本（PLATFORMS.md §6.6 闸门 b）：退出上传那道闸门与
    /// `sync.status` 都读它（一处记账、两处看同一份）；立/撤的时机写在 [`LaunchSync`] 头上。
    launch_sync: LaunchSync,
    /// daemon 实际启动的会话使用的存档根，按会话 ID 保存直到它的退出事件。
    launch_save_roots: Mutex<HashMap<String, crate::wine::SaveRoot>>,
    /// 本机内容值的登记簿（§6.8 A 的横幅要显示"本机 digest 前 8 位"，而 §6.1/§6.4 又要求
    /// 平时绝不读存档内容 —— 所以只有真的算过一次才记在这里，见
    /// [`crate::sync::digest_cache`] 与 `sync_rpc::banner` 的文件头）。
    digests: crate::sync::digest_cache::DigestCache,
}

/// 两个凭据文件的位置:主密码加密的那份,与默认的明文那份。它们永远是同一目录
/// 的邻居(见 `config::secrets_path` / `config::plain_secrets_path`)。
pub(super) struct CredentialPaths {
    secrets: std::path::PathBuf,
    plain: std::path::PathBuf,
}

impl SyncState {
    /// 打开配置选定的后端，不按桌面会话自动切换。
    pub(super) fn system(storage: Option<CredentialStorage>) -> Self {
        let path = crate::config::secrets_path();
        let plain = crate::config::plain_secrets_path();
        let keyring = Keyring::open_at(storage, &path, &plain, crate::config::is_portable_config());
        Self::new(keyring, path, plain)
    }

    fn new(
        keyring: Keyring,
        secrets_path: std::path::PathBuf,
        plain_path: std::path::PathBuf,
    ) -> Self {
        Self {
            keyring: Mutex::new(keyring),
            paths: Mutex::new(CredentialPaths {
                secrets: secrets_path,
                plain: plain_path,
            }),
            records: Mutex::new(HashMap::new()),
            ui_revision: Default::default(),
            launch_sync: LaunchSync::new(),
            launch_save_roots: Mutex::default(),
            digests: crate::sync::digest_cache::DigestCache::new(),
        }
    }

    pub(super) fn secrets_path(&self) -> std::path::PathBuf {
        self.paths
            .lock()
            .map(|paths| paths.secrets.clone())
            .unwrap_or_else(|_| crate::config::secrets_path())
    }

    /// 明文凭据文件的路径(默认落点)。
    pub(super) fn plain_path(&self) -> std::path::PathBuf {
        self.paths
            .lock()
            .map(|paths| paths.plain.clone())
            .unwrap_or_else(|_| crate::config::plain_secrets_path())
    }

    /// 配置换了目录,凭据跟着走(BUG-27)。
    ///
    /// `target` 是**新配置文件的路径** —— 凭据落在它旁边,与
    /// `config::secrets_path()` 的定义一致("凭据是配置形状的,一台机器一份")。
    /// `KOTORI_SECRETS_FILE` 钉死时什么也不做:那种情况下下次启动还是它赢。
    ///
    /// 失败时**不改**记下来的路径,调用方(切来源那条 RPC)因此会在切配置**之前**
    /// 报错 —— 宁可什么都不切,也不要留下"配置去了便携目录、凭据还在老地方"这种
    /// 半截状态,那正是这条 bug 的样子。
    pub(super) fn prepare_credential_relocation(
        &self,
        target: &std::path::Path,
        portable: bool,
    ) -> Result<Option<(CredentialPaths, Keyring)>, String> {
        let keyring = self.keyring();
        if portable && keyring.storage() == Some(CredentialStorage::System) {
            return Err("便携配置不支持系统密钥环，请先在云同步设置里把凭据迁移至文件".into());
        }
        if crate::config::secrets_path_is_pinned() {
            return Ok(None);
        }
        let dir = target.parent().unwrap_or_else(|| std::path::Path::new("."));
        let secrets = dir.join("secrets.json");
        let plain = dir.join("credentials.json");
        {
            let paths = self
                .paths
                .lock()
                .map_err(|_| "凭据路径记录坏了".to_string())?;
            if paths.secrets == secrets && paths.plain == plain {
                return Ok(None);
            }
        }
        let moved = keyring
            .relocate(&secrets, &plain)
            .map_err(|e| format!("把凭据搬到 {} 失败: {e}", dir.display()))?;
        Ok(Some((CredentialPaths { secrets, plain }, moved)))
    }

    pub(super) fn commit_credential_relocation(
        &self,
        prepared: Option<(CredentialPaths, Keyring)>,
    ) {
        if let Some((paths, store)) = prepared {
            self.adopt(store);
            *self.paths.lock().unwrap_or_else(|error| error.into_inner()) = paths;
        }
    }

    /// Use one specific store, and never second-guess it (tests do this).
    #[cfg(test)]
    pub(super) fn with_keyring(keyring: Keyring) -> Self {
        Self::new(
            keyring,
            crate::config::secrets_path(),
            crate::config::plain_secrets_path(),
        )
    }

    /// A store plus chosen file paths: a test points them at a throw-away
    /// directory so the real `~/.config/kotori/` is never touched.
    #[cfg(test)]
    pub(super) fn with_keyring_at(keyring: Keyring, secrets_path: std::path::PathBuf) -> Self {
        let plain = plain_sibling(&secrets_path);
        Self::new(keyring, secrets_path, plain)
    }

    /// A daemon that finds an existing master-password file, as after a restart.
    #[cfg(test)]
    pub(super) fn from_master_file(secrets_path: std::path::PathBuf) -> Self {
        let keyring = Keyring::encrypted_file(&secrets_path);
        let plain = plain_sibling(&secrets_path);
        Self::new(keyring, secrets_path, plain)
    }

    /// Switch to a store we just created, and stop second-guessing the choice.
    pub(super) fn adopt(&self, keyring: Keyring) {
        if let Ok(mut current) = self.keyring.lock() {
            *current = keyring;
        }
    }

    /// The store in use.
    pub(super) fn keyring(&self) -> Keyring {
        let Ok(current) = self.keyring.lock() else {
            return Keyring::memory();
        };
        current.clone()
    }

    fn remember(&self, game_id: &str, action: &str, outcome: &GameOutcome) {
        let detail = outcome.error.clone().unwrap_or_else(|| {
            let done = outcome
                .locations
                .iter()
                .filter(|l| l.action != "skipped")
                .count();
            if done == 0 {
                "没有需要同步的变化".to_string()
            } else {
                format!("{done} 个位置已{action}")
            }
        });
        self.record(game_id, action, outcome.ok, detail);
    }

    /// 一条**没有真的同步过**的留痕：跳过与失败都要记。
    ///
    /// ⚠ 跳过时什么都不记是有代价的（用户 2026-09-28 报的"退出后没有自动上传"）：
    /// 界面上留着的还是**上一次**那条"上传成功" —— 一局玩完什么也没传，界面却在撒谎，
    /// 而用户能看到的只有一句"看起来同步过"。
    fn remember_note(&self, game_id: &str, action: &str, ok: bool, detail: impl Into<String>) {
        self.record(game_id, action, ok, detail.into());
    }

    fn record(&self, game_id: &str, action: &str, ok: bool, detail: String) {
        if let Ok(mut records) = self.records.lock() {
            records.insert(
                game_id.to_string(),
                SyncRecord {
                    at: chrono::Utc::now(),
                    ok,
                    action: action.to_string(),
                    detail,
                },
            );
            self.ui_revision
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// When a game was last synced, and how it went.
#[derive(Debug, Clone, Serialize)]
pub struct SyncRecord {
    pub at: chrono::DateTime<chrono::Utc>,
    pub ok: bool,
    pub action: String,
    pub detail: String,
}

/// Fields a client may change on the sync settings.
///
/// ⚠ `deny_unknown_fields` 是**故意**的（照 `GamePatch` 的规矩来）：没有它的时候，
/// 调用方多发一个键（比如界面新加了一项、而这里忘了跟上）会被**静默丢掉**，却仍然
/// 拿到 `success: true` —— 调用方以为改了配置，其实一个字节都没动。写这两个"程序
/// 位置"时就真踩了一次：界面把 `kopia_binary` 发出去了，这里没这个字段，用户填的
/// 路径消失了而且不报错（e2e 抓到的）。现在这种包法直接报"参数无效"。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsPatch {
    enabled: Option<bool>,
    background_auto_sync: Option<bool>,
    engine: Option<SyncEngine>,
    endpoint: Option<String>,
    bucket: Option<String>,
    /// 旧配置展示的默认桶；检查与写入在同一笔配置事务中完成。
    #[serde(default)]
    use_default_bucket_if_empty: bool,
    prefix: Option<String>,
    keep_versions: Option<u32>,
    /// 两个引擎的可执行文件在哪（空串 = 清掉，回到"自己找"）。
    rclone_binary: Option<String>,
    kopia_binary: Option<String>,
}

/// A password a client sent, plus "yes, I mean it" when the change cannot be
/// undone. Used by the master-password file (the sync password it used to serve
/// went away with the crypt layer).
#[derive(Debug, Deserialize)]
pub(super) struct Password {
    #[serde(default)]
    pub(super) password: String,
    #[serde(default)]
    pub(super) force: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Credentials {
    #[serde(default)]
    key_id: String,
    #[serde(default)]
    app_key: String,
}

impl Daemon {
    /// Build a runner for the current settings, or explain why we cannot.
    fn sync_runner(&self, settings: &SyncConfig) -> Result<Runner, String> {
        Runner::new(settings.clone(), self.sync.keyring()).map_err(|e| e.to_string())
    }

    /// The name and resolved locations of a game that is ready to sync.
    async fn sync_targets(&self, game_id: &str) -> Result<(String, Vec<SaveTarget>), String> {
        let config = self.config.read().await;
        let game = config
            .games
            .get(game_id)
            .ok_or_else(|| format!("配置中找不到游戏: {game_id}"))?;
        if game.save_paths.is_empty() {
            return Err(format!("「{}」还没有配置存档位置", game.name));
        }
        let targets = sync::targets(game, &config)?;
        Ok((game.name.clone(), targets))
    }

    /// Change the non-secret sync settings.
    pub(super) async fn rpc_sync_set_settings(
        &self,
        patch: SettingsPatch,
    ) -> Result<Value, String> {
        let touches_target = patch.enabled.is_some()
            || patch.engine.is_some()
            || patch.endpoint.is_some()
            || patch.bucket.is_some()
            || patch.prefix.is_some();
        let background_only = patch.background_auto_sync.is_some()
            && !touches_target
            && !patch.use_default_bucket_if_empty
            && patch.keep_versions.is_none()
            && patch.rclone_binary.is_none()
            && patch.kopia_binary.is_none();
        let mut default_bucket_applied = false;
        let value = self
            .mutate_config(|config| {
                let mut candidate = config.sync.clone();
                let previous_engine = candidate.engine;

                if let Some(enabled) = patch.enabled {
                    candidate.enabled = enabled;
                }
                // 点启用或确认默认桶时，只补事务读到的空值；显式提交的桶名优先。
                if (patch.enabled == Some(true) || patch.use_default_bucket_if_empty)
                    && patch.bucket.is_none()
                    && candidate.bucket.trim().is_empty()
                {
                    candidate.bucket = crate::config::DEFAULT_SYNC_BUCKET.to_owned();
                    default_bucket_applied = true;
                }
                if let Some(enabled) = patch.background_auto_sync {
                    candidate.background_auto_sync = enabled;
                }
                if let Some(engine) = patch.engine {
                    candidate.engine = engine;
                }
                if let Some(value) = &patch.endpoint {
                    candidate.endpoint = clean_endpoint(value)?;
                }
                if let Some(value) = &patch.bucket {
                    candidate.bucket = clean_bucket(value)?;
                }
                if let Some(value) = &patch.prefix {
                    candidate.prefix = clean_prefix(value)?;
                }
                if let Some(keep) = patch.keep_versions {
                    if keep > MAX_KEEP_VERSIONS {
                        return Err(format!("保留版本数最多 {MAX_KEEP_VERSIONS}（当前 {keep}）"));
                    }
                    candidate.keep_versions = keep;
                }
                // 两个"程序位置"：界面填什么就是什么（目录或完整路径都行，怎么解释见
                // `sync::executables`）。空串 = 清掉，回到自己找。
                if let Some(value) = &patch.rclone_binary {
                    candidate.rclone_binary = value.trim().to_string();
                }
                if let Some(value) = &patch.kopia_binary {
                    candidate.kopia_binary = value.trim().to_string();
                }

                // 自动后台同步是独立设置；旧配置的云目标无效也可以关掉它。
                if candidate.enabled && !background_only {
                    sync::validate(&candidate).map_err(|e| e.to_string())?;
                }

                config.sync = candidate.clone();
                tracing::info!(
                    "sync settings updated (enabled={}, engine={:?}, keep_versions={})",
                    candidate.enabled,
                    candidate.engine,
                    candidate.keep_versions
                );
                // 换引擎要专门告诉 UI：两个引擎在桶里各写各的区域，换了之后对面那些
                // 版本**不会**被读出来（数据还在桶里，只是看不见），而这件事不会报错。
                let engine_changed = candidate.engine != previous_engine;
                Ok(json!({
                    "settings": candidate,
                    "engine_changed": engine_changed,
                }))
            })
            .await?;
        // 存下来了才算数：顺手把本机那份索引缓存刷一次（后台，见那个方法上的说明）。
        // 只有碰到"云目标是哪一个"的那几个字段才值得刷 —— 改保留版本数不影响缓存。
        self.refresh_index_after_settings(touches_target || default_bucket_applied);
        Ok(value)
    }

    /// 设置（或清除）kopia 仓库密码。
    ///
    /// 留空 = 清除 = 回到默认的 `kotori`。默认密码意味着"任何拿到桶的人都能解开"，
    /// 所以这条 RPC 的回话里带着 [`DEFAULT_PASSWORD_USED`] 让 UI 能如实提醒。
    pub(super) fn rpc_sync_set_kopia_password(&self, password: Password) -> Result<Value, String> {
        let value = password.password.trim();
        if value.is_empty() {
            self.sync
                .keyring()
                .clear(SecretKey::KopiaPassword)
                .map_err(|e| e.to_string())?;
            tracing::info!("kopia repository password cleared (back to the default)");
            return Ok(json!({ "cleared": true, "using_default": true }));
        }
        self.sync
            .keyring()
            .set(SecretKey::KopiaPassword, value)
            .map_err(|e| e.to_string())?;
        tracing::info!("kopia repository password stored in the keyring");
        Ok(json!({ "stored": true, "using_default": false }))
    }

    /// Store (or clear) the B2 credentials.
    pub(super) fn rpc_sync_set_credentials(
        &self,
        credentials: Credentials,
    ) -> Result<Value, String> {
        let key_id = credentials.key_id.trim();
        let app_key = credentials.app_key.trim();

        if key_id.is_empty() && app_key.is_empty() {
            self.sync
                .keyring()
                .clear(SecretKey::B2KeyId)
                .map_err(|e| e.to_string())?;
            self.sync
                .keyring()
                .clear(SecretKey::B2AppKey)
                .map_err(|e| e.to_string())?;
            // 凭据没了，那份记着旧凭据的 kopia 连接也不该再用（BUG-21）。
            crate::sync::engine::forget_connection();
            return Ok(json!({ "cleared": true }));
        }

        if key_id.is_empty() || app_key.is_empty() {
            return Err("key id 和 application key 要一起填".to_string());
        }

        self.sync
            .keyring()
            .set(SecretKey::B2KeyId, key_id)
            .map_err(|e| e.to_string())?;
        self.sync
            .keyring()
            .set(SecretKey::B2AppKey, app_key)
            .map_err(|e| e.to_string())?;
        tracing::info!("B2 credentials stored in the keyring");
        // ⚠ 换过 key 之后必须让 kopia 重连：那份 `repository.config` 里存的是旧凭据，
        // 不重连就会变成"key 明明保存成功了，同步还报旧凭据的错"（BUG-21）。
        crate::sync::engine::forget_connection();
        Ok(json!({ "stored": true }))
    }
}

/// The endpoint is optional and rarely needed; when it *is* set it has to be
/// something rclone can actually use, which is checked by [`sync::validate_endpoint`].
fn clean_endpoint(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    sync::validate_endpoint(trimmed).map_err(|e| e.to_string())?;
    Ok(trimmed.to_string())
}

fn clean_bucket(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('/') || trimmed.contains(char::is_whitespace) {
        return Err(format!("bucket 名里不能有斜杠或空格（当前 {trimmed}）"));
    }
    Ok(trimmed.to_string())
}

/// The prefix is a folder inside the bucket that kotori owns. Keep it relative
/// and free of `..` so it can never be pointed at something else.
fn clean_prefix(value: &str) -> Result<String, String> {
    let trimmed = value.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err("prefix 不能为空（它是 kotori 在 bucket 里独占的目录）".to_string());
    }
    if trimmed.contains("..") {
        return Err("prefix 里不能有 ..".to_string());
    }
    if trimmed.contains('\\') || trimmed.contains(':') {
        return Err("prefix 用 / 分隔，不要用 \\ 或 :".to_string());
    }
    Ok(trimmed.to_string())
}

mod actions;
mod background;
mod banner;
mod credentials;
pub(super) use credentials::CredentialStorageRequest;
mod delete;
mod exit_upload;
mod identity;
mod index;
mod launch_cloud;
mod launch_report;
mod launch_sync;
mod matching;
mod observation;
mod pairing;
mod rows;
mod scope;
mod selfcheck;
mod status;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_credentials;

// 「退出后自动上传为什么没跑」那一族。`actions`（真的去传）与 `status`（报给界面）
// 共用同一份判据与文案，见 `exit_upload` 顶上的说明。
pub(in crate::daemon) use exit_upload::{ExitUpload, Refusal, SkipReason, exit_upload_gate};
// 「本次启动前跟云端对上过账」那块牌子：`launch_sync` 立它，`actions`/`status` 读它。
pub(in crate::daemon) use launch_sync::LaunchSync;
