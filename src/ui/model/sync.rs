//! 云同步的状态:设置页要显示的那一份(`SyncStatus`)、凭据三级存储
//! (`CredentialStore`)、以及可编辑的一半(`SyncForm`)。
//!
//! 措辞在这里定(三级存储各自怎么说、凭据到底存到哪一级),页面只显示 —— 所以它
//! 和 `parse::sync` 里的 `credentials_label` 是一对,而不是和游戏状态住一起。

use crate::ui::*;
use std::collections::BTreeSet;

/// 启动前那一问里"**疑似找到的那一条**"（daemon 只报事实）。
///
/// 名字与摘要**不在这里拼** —— 由 `model::cloud::identity_label` 生成，与单游戏页的
/// 「当前绑定」那一行是同一个函数（用户 2026-09-24："弹窗显示的近似游戏信息使用的是和
/// 设置页面给出信息一样的函数就可以了"）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncAskCloud {
    pub cloud_id: String,
    pub cloud_key: String,
    pub name: String,
    pub versions: u64,
    pub latest: String,
    pub size: u64,
}

/// One game's sync situation, as reported by `sync.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncGameRow {
    pub id: String,
    pub name: String,
    pub locations: u64,
    /// Set when a save location cannot be resolved right now (unplugged disk,
    /// removed prefix) — better to say so than to fail at sync time.
    pub problem: Option<String>,
    /// **退出后不会自动上传**的原因（`None` = 会自动传）。
    ///
    /// 用户 2026-09-28 在 Windows 上报的"退出时没有自动上传"就是它：四道闸门（总开关、
    /// 这一款的开关、没配存档位置、位置解析不出来）里任意一道关着，退出后都不会传，
    /// 而手动「立即同步」**不受**这些闸门限制 —— 于是"手动能传、自动不传"，界面上却
    /// 一个字都不说。这里是 daemon 用 `exit_upload_gate` 算出来的原话。
    pub auto_upload_blocked: Option<String>,
    /// Human-readable "when and how it went" for the last sync.
    pub last: Option<String>,
    /// 这一款现在绑的云端身份（空 = 还没绑）。单游戏页要显示它，并且能换绑。
    pub cloud_id: String,
    /// 那条身份在桶里的落点（本机记着的那份；显示与换绑都要）。
    pub cloud_key: String,
    /// 云端记下的名字（从本机缓存索引里查的**镜像**，可能还没刷新到）。
    pub cloud_name: String,
    /// 云端有几版、最近一版的原始名字、那一版多大（摘要用；索引里没有就是 0 / 空）。
    pub cloud_versions: u64,
    pub cloud_latest: String,
    pub cloud_size: u64,
}

impl SyncGameRow {
    /// 现在绑没绑上云端那一条。
    pub(in crate::ui) fn is_bound(&self) -> bool {
        !self.cloud_id.is_empty()
    }
}

impl SyncGameRow {
    /// One line describing the last sync of this game.
    pub(in crate::ui) fn last_label(&self) -> String {
        match &self.last {
            Some(last) => last.clone(),
            None => "还没同步过".to_string(),
        }
    }
}

/// Cloud-sync state for the settings page. Never carries a secret *value*.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncStatus {
    /// The non-secret settings, as stored (`[sync]` in the config).
    pub settings: Value,
    pub remote: String,
    pub rclone: Option<String>,
    /// kopia 可执行文件；没有就是没装（那条路走不通，另一条照常）。
    pub kopia: Option<String>,
    /// 当前生效的引擎：`rclone` | `kopia`。两个引擎在桶里各写各的区域，所以这一条
    /// 必须显示出来 —— 选错了不会报错，只会"看不见对面的存档"。
    pub engine: String,
    /// kopia 仓库在桶里的前缀（"连接信息"要给用户看的几个值之一）。
    pub kopia_prefix: String,
    pub keyring: String,
    pub ephemeral: bool,
    /// `system` | `encrypted-file` | `session-only`.
    pub store_kind: String,
    /// Only meaningful for `encrypted-file`.
    pub store_locked: bool,
    pub store_problem: String,
    pub system_storage_supported: bool,
    pub can_start_empty: bool,
    /// `keyring.store.path` —— 明文/加密两种文件模式下就是那个文件的路径
    /// (系统密钥环与内存那一级没有路径,是空串)。
    pub store_path: String,
    /// 主密码凭据文件的路径。三种存储下 daemon 都会报它(`keyring.secrets_file`),
    /// 而 `store_path` 只在文件模式里才有 —— 所以"凭据会存到哪"一律用它。
    pub master_file: String,
    pub min_master_password: usize,
    pub secrets: Vec<String>,
    pub ready: bool,
    pub problem: Option<String>,
    pub games: Vec<SyncGameRow>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(in crate::ui) struct BackgroundSyncStatus {
    pub running: bool,
    #[serde(default)]
    pub revision: u64,
    pub issues: Vec<BackgroundSyncIssue>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(in crate::ui) struct BackgroundSyncIssue {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub detail: String,
}

impl BackgroundSyncStatus {
    pub(in crate::ui) fn summary(&self) -> String {
        if self.running || self.issues.is_empty() {
            return String::new();
        }
        let conflicts = self
            .issues
            .iter()
            .filter(|issue| issue.kind == "conflict")
            .count();
        let others = self.issues.len() - conflicts;
        let detail = match (conflicts, others) {
            (0, others) => format!("{others} 款未同步"),
            (conflicts, 0) => format!("{conflicts} 款存档有冲突，已跳过"),
            (conflicts, others) => format!("{conflicts} 款存档有冲突，另有 {others} 款未同步"),
        };
        let names = self
            .issues
            .iter()
            .take(3)
            .map(|issue| issue.name.as_str())
            .collect::<Vec<_>>();
        let remaining = self.issues.len() - names.len();
        let more = if remaining > 0 {
            format!("等 {} 款", self.issues.len())
        } else {
            String::new()
        };
        format!(
            "自动后台同步：{detail}（{}{more}）。进入游戏查看详情。",
            names.join("、")
        )
    }
}

impl SyncStatus {
    /// Whether one of our credential slots is filled. `sync.status` reports
    /// account names only — never a value.
    pub(in crate::ui) fn has_secret(&self, account: &str) -> bool {
        self.secrets.iter().any(|a| a == account)
    }

    /// 凭据现在存在哪一级(ADR-014)。
    pub(in crate::ui) fn store(&self) -> CredentialStore {
        CredentialStore::from_wire(&self.store_kind)
    }
}

/// 凭据三级存储里**现在生效**的那一级。
///
/// 这是 UI 最容易说错的一件事:没有密钥环的机器上凭据只在内存里,说成"已存入系统
/// 密钥环"就是在骗用户 —— 他会以为重启之后还在。所以措辞一律从这里取,别在文案里
/// 写死某一级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::ui) enum CredentialStore {
    /// 系统密钥环(Secret Service;Windows 上是将来要接的凭据管理器)。
    System,
    /// **默认落点**:明文凭据文件(权限 0600),见 `secrets/plain.rs`。
    #[default]
    Plain,
    /// 可选:主密码加密文件(Argon2id + ChaCha20-Poly1305,见 `secrets/encrypted.rs`)。
    File,
    /// 仅本次会话:本机没有可持久化的后端,守护进程一重启就没了。
    Session,
}

impl CredentialStore {
    /// `sync.status` 里的 `keyring.store.kind`；尚未取得状态时展示配置默认值。
    pub(in crate::ui) fn from_wire(kind: &str) -> Self {
        match kind {
            "system" => Self::System,
            "encrypted-file" => Self::File,
            "session-only" => Self::Session,
            _ => Self::Plain,
        }
    }

    /// 页面用它挑要画哪一块(见 `sync.slint` 的 `store-kind`:
    /// 0 密钥环 / 1 加密文件 / 2 内存 / 3 明文文件)。
    pub(in crate::ui) fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::File => 1,
            Self::Session => 2,
            Self::Plain => 3,
        }
    }

    /// 用户看到的这一级的名字,能直接接在"存入 / 删除"后面。
    pub(in crate::ui) fn name(self) -> &'static str {
        match self {
            Self::System => "系统密钥环",
            Self::Plain => "明文凭据文件",
            Self::File => "主密码凭据文件",
            Self::Session => "本次会话的内存",
        }
    }

    /// 保存成功后的落点说明。`what` 是"凭据"或"同步密码"。
    ///
    /// 三级的说法必须分开写:"已存入系统密钥环、磁盘上没有明文"这套词只对第一级成立 ——
    /// 文件那一级是加密落盘的,内存那一级则在守护进程重启后就没了。
    pub(in crate::ui) fn saved_note(self, what: &str) -> String {
        match self {
            Self::System => format!("{what}已存入系统密钥环（磁盘上没有明文）"),
            Self::Plain => {
                format!(
                    "{what}已保存到明文凭据文件（权限 0600，只有你能读；想更严可以设主密码加密）"
                )
            }
            Self::File => format!("{what}已加密写入主密码凭据文件（只有主密码能打开它）"),
            Self::Session => format!(
                "{what}只在本次会话的内存里 —— 本机没有可用的密钥环，设一个主密码才能留住它"
            ),
        }
    }

    /// 只有内存可用时,保存被拒绝的理由。
    ///
    /// 内存那一级是**过渡态**(例如命令行"先存凭据、再封进文件"),不能当作落点:
    /// 没有密钥环的机器(含尚未接凭据管理器的 Windows)必须先把主密码设起来,
    /// 否则用户以为存好了,重启后凭据就没了。
    pub(in crate::ui) fn needs_master_password() -> &'static str {
        "本机既没有系统密钥环、凭据文件也写不下去（查一下配置目录的写权限）。\
         在那之前凭据只会留在内存里，守护进程一重启就没了"
    }
}

/// `[sync] engine` 的取值。
///
/// 缺失、认不出来、或者干脆是个空串 —— 一律按 `rclone` 算：这个键是 2026-09-16
/// 才有的，在那之前写下的每一份配置当年级的都是 rclone。
pub(in crate::ui) fn engine_field(settings: &Value) -> String {
    match settings.get("engine").and_then(|v| v.as_str()) {
        Some("kopia") => "kopia".to_string(),
        _ => "rclone".to_string(),
    }
}

/// 换引擎之后**必须说出口**的那句话。
///
/// 两个引擎在桶里各写各的区域：换过去之后，另一个引擎传的版本**不会**出现在列表里
/// —— 数据都还在桶里，只是这边读不出来，而这**不会报错**。daemon 专门回了
/// `engine_changed` 就是为了它（见 `daemon::sync_rpc::rpc_sync_set_settings`）；
/// 从前的 UI 把这个回包整个丢掉了，于是这条警告一次都没显示过。
///
/// 措辞放这里（而不是 `.slint` 里），因为它要被测：两个引擎各自的名字来自
/// [`SyncEngine::label`] 的同一套说法，不能一处写 "rclone(zip)"、另一处写 "rclone"。
pub(in crate::ui) fn engine_switched_note(engine: &str) -> String {
    use crate::config::SyncEngine;
    let (switched_to, unseen) = if engine == "kopia" {
        (SyncEngine::Kopia, SyncEngine::Rclone)
    } else {
        (SyncEngine::Rclone, SyncEngine::Kopia)
    };
    format!(
        "已改用 {}：{} 传上去的版本不会显示在这里（数据还在 bucket 里，只是这边读不出来）",
        switched_to.label(),
        unseen.label()
    )
}

/// The editable half of the sync settings.
#[derive(Debug, Clone, Default)]
pub(in crate::ui) struct SyncForm {
    pub(in crate::ui) loaded: bool,
    /// 保存开始时把已发送的字段移到 `saving`；期间继续编辑会重新进入 `edited`。
    edited: BTreeSet<SyncField>,
    saving: BTreeSet<SyncField>,
    default_bucket_pending: bool,
    pub(in crate::ui) enabled: bool,
    /// 选的引擎：`rclone` | `kopia`。空串按 `rclone` 算（老配置没有这个键）。
    pub(in crate::ui) engine: String,
    pub(in crate::ui) endpoint: String,
    pub(in crate::ui) bucket: String,
    pub(in crate::ui) prefix: String,
    pub(in crate::ui) keep_versions: String,
    /// 两个引擎的可执行文件在哪（**用户填的**；空 = 由 kotori 自己找）。
    ///
    /// 填目录或完整路径都行 —— 用户在 Windows 上从资源管理器复制过来的是目录，
    /// 而"把程序放在一个目录里、不配 PATH"正是这一项存在的理由
    /// （见 `crate::sync::executables` 的四步查找）。
    pub(in crate::ui) rclone_binary: String,
    pub(in crate::ui) kopia_binary: String,
    pub(in crate::ui) key_id: String,
    pub(in crate::ui) app_key: String,
    /// Master password for the credential file (unlock, or set one up).
    pub(in crate::ui) master_password: String,
    /// kopia 仓库密码。**可以留空** —— 留空就是用默认的 `kotori`。
    pub(in crate::ui) kopia_password: String,
    /// 删除主密码凭据文件前的二次确认(里面的凭据会一起消失)。
    pub(in crate::ui) confirm_master_delete: bool,
    pub(in crate::ui) pending_storage: i32,
    pub(in crate::ui) confirm_storage: bool,
    /// kopia 的"连接信息"默认折叠 —— 里面有桶名和密码状态,不该一打开就摊开。
    pub(in crate::ui) connection_revealed: bool,
    /// 表单下面那句话。**带语义**（B13）：写入的人显式说这是好消息还是坏消息，
    /// `render` 只读标记，绝不从文字里猜（见 [`super::form_msg`]）。
    pub(in crate::ui) msg: Option<super::FormMsg>,
    pub(in crate::ui) busy: bool,
}

impl SyncForm {
    const SETTINGS: [(SyncField, &'static str); 6] = [
        (SyncField::Endpoint, "endpoint"),
        (SyncField::Bucket, "bucket"),
        (SyncField::Prefix, "prefix"),
        (SyncField::KeepVersions, "keep_versions"),
        (SyncField::RcloneBinary, "rclone_binary"),
        (SyncField::KopiaBinary, "kopia_binary"),
    ];

    fn input_mut(&mut self, field: SyncField) -> &mut String {
        match field {
            SyncField::Endpoint => &mut self.endpoint,
            SyncField::Bucket => &mut self.bucket,
            SyncField::Prefix => &mut self.prefix,
            SyncField::KeepVersions => &mut self.keep_versions,
            SyncField::RcloneBinary => &mut self.rclone_binary,
            SyncField::KopiaBinary => &mut self.kopia_binary,
            SyncField::KeyId => &mut self.key_id,
            SyncField::AppKey => &mut self.app_key,
        }
    }

    pub(in crate::ui) fn edit(&mut self, field: SyncField, value: String) {
        *self.input_mut(field) = value;
        if !matches!(field, SyncField::KeyId | SyncField::AppKey) {
            self.edited.insert(field);
        }
    }

    #[cfg(test)]
    pub(in crate::ui) fn settings_dirty(&self) -> bool {
        !self.edited.is_empty() || !self.saving.is_empty()
    }

    /// Fill the form from what the daemon reports. Secrets are never echoed, so
    /// their inputs are left alone here: they are only cleared when a save
    /// actually consumed them (`SyncCredentialsSaved`).
    pub(in crate::ui) fn apply(&mut self, _status: &SyncStatus, settings: &Value) {
        self.loaded = true;
        self.confirm_master_delete = false;
        if !self.busy {
            self.enabled = settings["enabled"].as_bool().unwrap_or(false);
            self.engine = engine_field(settings);
        }
        let bucket = settings["bucket"].as_str().unwrap_or_default();
        self.default_bucket_pending = bucket.trim().is_empty();
        for (field, key) in Self::SETTINGS {
            if self.edited.contains(&field) || self.saving.contains(&field) {
                continue;
            }
            let value = match field {
                SyncField::Bucket if self.default_bucket_pending => {
                    crate::config::DEFAULT_SYNC_BUCKET.into()
                }
                SyncField::KeepVersions => settings[key].as_u64().unwrap_or(0).to_string(),
                _ => str_field(settings, key),
            };
            *self.input_mut(field) = value;
        }
    }

    pub(in crate::ui) fn begin_settings_save(
        &mut self,
    ) -> Result<serde_json::Map<String, Value>, String> {
        let mut patch = serde_json::Map::new();
        if self.default_bucket_pending && !self.edited.contains(&SyncField::Bucket) {
            patch.insert("use_default_bucket_if_empty".into(), Value::Bool(true));
        }
        for (field, key) in Self::SETTINGS {
            if !self.edited.contains(&field) {
                continue;
            }
            let text = self.input_mut(field).trim();
            let value = match field {
                SyncField::KeepVersions if text.is_empty() => Value::from(0),
                SyncField::KeepVersions => Value::from(
                    text.parse::<u32>()
                        .map_err(|_| format!("保留份数必须是整数（当前 {text}）"))?,
                ),
                _ => Value::String(text.to_owned()),
            };
            patch.insert(key.into(), value);
        }
        self.saving = std::mem::take(&mut self.edited);
        Ok(patch)
    }

    pub(in crate::ui) fn finish_settings_save(&mut self, success: bool) {
        if success {
            self.saving.clear();
        } else {
            self.edited.append(&mut self.saving);
        }
    }
}

/// 单独保存开关，避免普通同步表单的草稿覆盖已经生效的值。
pub(in crate::ui) fn background_auto_sync_patch(enabled: bool) -> serde_json::Map<String, Value> {
    crate::rpc::params([("background_auto_sync", Value::Bool(enabled))])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::{sync_payload, sync_status_fixture};

    #[test]
    fn an_empty_legacy_bucket_can_be_saved_without_retyping_it() {
        let mut form = SyncForm::default();
        let status = sync_status_fixture();
        form.apply(&status, &serde_json::json!({"bucket": ""}));
        assert_eq!(form.bucket, crate::config::DEFAULT_SYNC_BUCKET);
        let patch = form.begin_settings_save().unwrap();
        assert_eq!(
            Value::Object(patch),
            serde_json::json!({"use_default_bucket_if_empty": true})
        );
        form.finish_settings_save(true);
        form.apply(&status, &serde_json::json!({"bucket": "my-private-bucket"}));
        assert_eq!(form.bucket, "my-private-bucket");
        assert!(form.begin_settings_save().unwrap().is_empty());
    }

    #[test]
    fn the_sync_form_seeds_from_settings_and_never_from_secrets() {
        let payload = sync_payload();
        let mut form = SyncForm::default();
        form.apply(&sync_status_fixture(), &payload["settings"]);

        assert!(form.loaded);
        assert!(form.enabled);
        assert_eq!(form.endpoint, "");
        assert_eq!(form.bucket, "kotori-saves");
        assert_eq!(form.prefix, "kotori");
        assert_eq!(form.keep_versions, "0");

        // The daemon reports *which* secrets exist, never their values, so the
        // inputs must start empty even though they are stored.
        assert!(form.key_id.is_empty());
        assert!(form.app_key.is_empty());

        form.edit(SyncField::Bucket, "  spaced  ".into());
        form.edit(SyncField::RcloneBinary, "  D:\\tools\\rclone  ".into());
        form.edit(SyncField::KopiaBinary, String::new());
        form.edit(SyncField::KeyId, "credential".into());
        let patch = form.begin_settings_save().unwrap();
        assert_eq!(
            Value::Object(patch),
            serde_json::json!({
                "bucket": "spaced", "rclone_binary": "D:\\tools\\rclone", "kopia_binary": "",
            })
        );
    }

    /// 填 `abc` 从前会被 `unwrap_or(0)` 变成 0,而 0 的语义是**永不删版本** —— 与"我要
    /// 限制保留份数"正好相反,界面还报"已保存"。留空仍然等于默认。
    #[test]
    fn a_keep_versions_that_is_not_a_number_is_refused() {
        let mut form = SyncForm::default();
        form.apply(&sync_status_fixture(), &sync_payload()["settings"]);

        form.edit(SyncField::KeepVersions, "abc".into());
        let error = form.begin_settings_save().unwrap_err();
        assert!(error.contains("保留份数"), "{error}");

        form.edit(SyncField::KeepVersions, "  ".into());
        assert_eq!(form.begin_settings_save().unwrap()["keep_versions"], 0);
    }

    /// 普通表单、独立开关和凭据存放方式发出去的设置键，加起来须覆盖 `[sync]`。
    ///
    /// 少了 = 用户改不了那一项（界面上有框、存不进去）；多了 = daemon 那边
    /// `deny_unknown_fields` 会报"参数无效"。
    ///
    /// 它和 daemon 侧的 `every_sync_config_key_is_accepted_by_its_settings_rpc`
    /// 是一对：那条保证"收得下"，这条保证"发得全"。两条都绿，这一层才算通 ——
    /// `kopia_binary` 当初就是漏在中间（界面发了、daemon 没收，谁都没吭声）。
    #[test]
    fn the_form_patches_exactly_the_keys_the_config_has() {
        let mut form = SyncForm::default();
        form.apply(&sync_status_fixture(), &sync_payload()["settings"]);

        for (field, _) in SyncForm::SETTINGS {
            form.edit(field, String::new());
        }
        let form_patch = form.begin_settings_save().unwrap();
        let immediate_settings = serde_json::json!({"enabled": false, "engine": "rclone"});
        let background_patch = background_auto_sync_patch(false);
        let storage_patch = crate::ui::tasks::credential_storage_patch("plain-file", false);
        assert_eq!(storage_patch["credential_storage"], "plain-file");
        assert_eq!(background_patch.len(), 1, "独立开关只提交自己的字段");
        assert_eq!(
            background_patch["background_auto_sync"].as_bool(),
            Some(false)
        );
        assert_eq!(
            background_auto_sync_patch(true)["background_auto_sync"].as_bool(),
            Some(true)
        );

        // 拼接键后排序，重复键照样会让断言失败，避免普通表单覆盖独立保存的开关。
        let mut patched: Vec<_> = form_patch
            .keys()
            .chain(immediate_settings.as_object().unwrap().keys())
            .chain(background_patch.keys())
            .chain(storage_patch.keys())
            .collect();
        let config = serde_json::to_value(crate::config::SyncConfig::default()).unwrap();
        let mut expected: Vec<_> = config.as_object().unwrap().keys().collect();
        patched.sort();
        expected.sort();

        assert_eq!(patched, expected, "界面发的键与 [sync] 的键对不上");
    }

    /// 换引擎那句话必须点名**另一个**引擎 —— 用户要知道自己"看不见"的是什么。
    ///
    /// 两个名字都取自 `SyncEngine::label`,和 daemon、环境检查页用的是同一套说法:
    /// 一处写 "rclone(zip)"、另一处写 "rclone",用户就没法把两句话对上。
    #[test]
    fn switching_the_engine_names_the_one_that_becomes_invisible() {
        let to_kopia = engine_switched_note("kopia");
        assert!(to_kopia.contains("已改用 kopia"), "{to_kopia}");
        assert!(to_kopia.contains("rclone(zip)"), "{to_kopia}");
        assert!(to_kopia.contains("不会显示"), "{to_kopia}");

        let to_rclone = engine_switched_note("rclone");
        assert!(to_rclone.contains("已改用 rclone(zip)"), "{to_rclone}");
        assert!(to_rclone.contains("kopia"), "{to_rclone}");

        // 认不出来的值按 rclone 算 —— 与 `engine_field` 同一条规矩（老配置没有这个键）,
        // 不能在这里玩出第三种说法。
        assert_eq!(engine_switched_note("???"), to_rclone);
    }
}
