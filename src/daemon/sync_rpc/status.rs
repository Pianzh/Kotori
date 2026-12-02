//! `sync.status`：设置页要的那一份状态（**没有一个密钥值**）。
//!
//! 从 `sync_rpc/mod.rs` 拆出来：那个文件是这一族的入口（常量、类型、runner 的构造、设置
//! 与凭据的写入），而"报一份状态"这一段自己就有一百三十多行，还牵着云端索引（每款当前绑
//! 的是哪一条、那一版多大 —— 都从本机缓存那份索引里查，零网络）。

use super::*;
use crate::config::{Config, GameConfig};
use crate::sync::index::CloudIndex;

impl Daemon {
    /// Everything the settings page needs, with no secret values in it.
    pub(in crate::daemon) async fn rpc_sync_status(&self) -> Result<Value, String> {
        // 用同一份配置快照查询记录和目标索引，不把配置锁带进后续查询。
        let config = self.config.read().await.clone();
        let settings = config.sync.clone();
        let rclone =
            sync::find_rclone(&settings.rclone_binary).map(|p| p.to_string_lossy().to_string());
        let kopia =
            sync::find_kopia(&settings.kopia_binary).map(|p| p.to_string_lossy().to_string());
        // 当前生效的引擎要哪个二进制。选中的那个没装 = 没准备好；另一个没有
        // 不影响什么（用户可以只装一个）。
        let engine_binary = match settings.engine {
            SyncEngine::Rclone => rclone.clone(),
            SyncEngine::Kopia => kopia.clone(),
        };
        let keyring = self.sync.keyring();
        let entries = keyring.all_entries();
        let secrets: Vec<_> = entries
            .iter()
            .flatten()
            .map(|(key, _)| key.account())
            .collect();
        let store_locked = matches!(
            keyring.kind(),
            crate::secrets::StoreKind::EncryptedFile { locked: true, .. }
        );
        let store_problem = entries
            .err()
            .filter(|_| !store_locked)
            .map(|error| error.to_string());
        let can_start_empty =
            secrets.is_empty() && keyring.storage() == Some(CredentialStorage::System);

        // Only meaningful once sync is on; an unfinished setup is not an error
        // while the user is still typing.
        // 只有"开着同步"时才谈"为什么跑不起来"：还在填的过程中不算错。
        // 判据本身在 `actions::readiness_problem`（它只依赖参数，所以能单独测）。
        let problem = if settings.enabled {
            store_problem.clone().or_else(|| {
                actions::readiness_problem(&settings, &keyring, engine_binary.as_deref())
            })
        } else {
            None
        };

        let records = self
            .sync
            .records
            .lock()
            .map(|records| records.clone())
            .unwrap_or_default();

        // 每款还要报"它现在绑的是云端哪一条"（用户 2026-09-24：单游戏页要显示当前绑定，
        // 并且能换绑 / 新建）。缺缓存时也不联网，查询设置不能发起云端扫描。
        let index = status_index(&settings);

        let mut games: Vec<Value> = config
            .games
            .iter()
            .map(|(id, game)| {
                self.sync_game_row(&config, id, game, index.as_ref(), records.get(id))
            })
            .collect();
        games.sort_by(|a, b| {
            a["name"]
                .as_str()
                .unwrap_or_default()
                .cmp(b["name"].as_str().unwrap_or_default())
        });

        Ok(json!({
            "settings": settings,
            "enabled": settings.enabled,
            "background_auto_sync": settings.background_auto_sync,
            "background_sync": self.background_sync.status(),
            "engine": settings.engine,
            "engine_label": settings.engine.label(),
            "rclone": rclone,
            "kopia": kopia,
            "keyring": {
                "backend": keyring.describe(),
                "ephemeral": keyring.is_ephemeral(),
                // Which store, and whether it still needs a password. The UI
                // needs both to offer "unlock" instead of "enter credentials".
                "store": keyring.kind(),
                "problem": store_problem,
                "can_start_empty": can_start_empty,
                "system_supported": cfg!(target_os = "linux") && !self.is_portable_source().await,
                "secrets_file": self.sync.secrets_path().display().to_string(),
                "min_master_password": crate::secrets::encrypted::MIN_MASTER_PASSWORD,
            },
            // Which entries exist — never what they contain.
            "secrets": secrets,
            "ready": settings.enabled && problem.is_none() && engine_binary.is_some(),
            "problem": problem,
            // rclone 那条路的远端；kopia 整个仓库落在 `kopia_prefix` 下。
            "remote": sync::remote_root(&settings),
            "kopia_prefix": sync::engine::repo_prefix(&settings),
            "pull_timeout_secs": PULL_TIMEOUT.as_secs(),
            "keep_versions_max": MAX_KEEP_VERSIONS,
            "games": games,
        }))
    }

    /// 详情页只查这一款；读缓存缺失时不会访问云端。
    pub(in crate::daemon) async fn rpc_sync_game_status(&self, id: &str) -> Result<Value, String> {
        let config = self.config.read().await.clone();
        let daemon = self.clone_shares();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let game = config
                .games
                .get(&id)
                .ok_or_else(|| format!("配置中找不到游戏: {id}"))?;
            let record = daemon
                .sync
                .records
                .lock()
                .ok()
                .and_then(|rows| rows.get(&id).cloned());
            let index = status_index(&config.sync);
            Ok(daemon.sync_game_row(&config, &id, game, index.as_ref(), record.as_ref()))
        })
        .await
        .map_err(|error| format!("读取游戏同步状态失败：{error}"))?
    }

    fn sync_game_row(
        &self,
        config: &Config,
        id: &str,
        game: &GameConfig,
        index: Option<&CloudIndex>,
        record: Option<&SyncRecord>,
    ) -> Value {
        let (count, scope, location_problem) =
            match sync::targets(game, config).and_then(|targets| {
                let scope = sync::root_scope::RootScope::from_targets(&targets)?;
                Ok((targets.len(), scope))
            }) {
                Ok((count, scope)) => (count, scope, None),
                Err(error) => (0, None, Some(error)),
            };
        let cloud_id = game.cloud_id.as_deref().unwrap_or_default();
        let cloud = index.filter(|_| !cloud_id.is_empty()).and_then(|index| {
            index
                .games
                .iter()
                .find(|game| game.identity.cloud_id == cloud_id)
        });
        // 与退出自动上传共用闸门和原因，界面无需重新判断。
        let auto_upload_blocked =
            exit_upload_gate(id, config, self.sync.launch_sync.is_settled(id))
                .err()
                .map(
                    |refusal| json!({ "reason": refusal.reason.code(), "detail": refusal.detail }),
                );
        json!({
            "id": id,
            "name": game.name,
            "locations": count,
            "save_paths": scope,
            "location_problem": location_problem,
            "auto_upload_blocked": auto_upload_blocked,
            "last": record,
            "cloud_id": cloud_id,
            "cloud_key": game.cloud_dir.as_deref().unwrap_or_default(),
            "cloud_name": cloud.map(|game| game.identity.name.as_str()).unwrap_or_default(),
            "cloud_versions": cloud.map(|game| game.versions).unwrap_or_default(),
            "cloud_latest": cloud.and_then(|game| game.latest.as_deref()).unwrap_or_default(),
            "cloud_save_paths": cloud.and_then(|game| game.save_paths.as_ref()),
            "cloud_size": cloud.map(|game| game.size).unwrap_or_default(),
        })
    }
}

fn status_index(settings: &SyncConfig) -> Option<CloudIndex> {
    let signature = sync::signature::of(settings)?;
    sync::index_cache::read_at(&crate::config::data_dir(), &signature)?.index
}

#[cfg(test)]
mod tests {
    use super::super::tests::{call, daemon_at};
    use super::*;

    #[tokio::test]
    async fn default_bucket_confirmation_only_fills_a_bucket_still_empty_at_save_time() {
        let (daemon, _) = daemon_at(Keyring::memory());
        let empty = call(
            &daemon,
            "sync.set_settings",
            r#"{"enabled":false,"bucket":""}"#,
        )
        .await;
        assert_eq!(empty["result"]["settings"]["bucket"], "");

        let default = call(
            &daemon,
            "sync.set_settings",
            r#"{"use_default_bucket_if_empty":true}"#,
        )
        .await;
        assert_eq!(
            default["result"]["settings"]["bucket"],
            crate::config::DEFAULT_SYNC_BUCKET
        );

        // A 看到空桶并显示默认值后，B 先设置桶名并打开同步。
        call(&daemon, "sync.set_settings", r#"{"bucket":""}"#).await;
        let other = call(
            &daemon,
            "sync.set_settings",
            r#"{"bucket":"b-bucket","enabled":true}"#,
        )
        .await;
        assert_eq!(other["result"]["settings"]["bucket"], "b-bucket");

        let stale = call(
            &daemon,
            "sync.set_settings",
            r#"{"prefix":"a-prefix","use_default_bucket_if_empty":true}"#,
        )
        .await;
        assert_eq!(stale["result"]["settings"]["prefix"], "a-prefix");
        assert_eq!(stale["result"]["settings"]["bucket"], "b-bucket");
        assert_eq!(stale["result"]["settings"]["enabled"], true);
    }

    #[tokio::test]
    async fn background_setting_round_trips_without_changing_the_master_switch() {
        let (daemon, path) = daemon_at(Keyring::memory());
        let initial = call(&daemon, "sync.status", "").await;
        assert_eq!(initial["result"]["background_auto_sync"], true);
        // 旧配置可能已开总开关、目标却无效；用户仍可以禁用后台同步。
        let mut config: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config.sync.bucket.clear();
        crate::config::save_to(&path, &config).unwrap();
        let saved = call(
            &daemon,
            "sync.set_settings",
            r#"{"background_auto_sync":false}"#,
        )
        .await;
        assert_eq!(saved["result"]["settings"]["background_auto_sync"], false);
        let status = call(&daemon, "sync.status", "").await;
        assert_eq!(status["result"]["background_auto_sync"], false);
        assert_eq!(status["result"]["enabled"], true);
        assert_eq!(status["result"]["settings"]["bucket"], "");
        let disk: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!disk.sync.background_auto_sync);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn single_game_status_matches_the_same_row_in_settings() {
        let (daemon, path) = daemon_at(Keyring::memory());
        let single = call(&daemon, "sync.game_status", r#"{"id":"demo"}"#).await;
        let status = call(&daemon, "sync.status", "").await;
        assert_eq!(single["result"]["id"], "demo", "{single}");
        assert_eq!(single["result"], status["result"]["games"][0]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
