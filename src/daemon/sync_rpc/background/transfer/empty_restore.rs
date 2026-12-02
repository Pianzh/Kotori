use super::*;
use crate::daemon::sync_rpc::launch_cloud::CloudNow;
use crate::sync::runner::{GameOutcome, LocationOutcome};
use crate::wine::SaveRoot;

pub(in crate::daemon::sync_rpc) enum RestoreSource<'a> {
    Manual,
    Launch(Option<&'a SaveRoot>),
}

impl Daemon {
    pub(in crate::daemon::sync_rpc) async fn restore_empty_from_cloud(
        &self,
        game_id: &str,
        settings: &SyncConfig,
        configured: &[SaveTarget],
        source: RestoreSource<'_>,
        cloud: &CloudNow,
    ) -> Result<Vec<SaveTarget>, String> {
        let CloudNow::Known {
            key,
            stamp,
            digest: Some(digest),
            scope,
        } = cloud
        else {
            return Err("云端没有可校验的存档版本".into());
        };
        let id = {
            let config = self.config.read().await;
            let game = config.games.get(game_id).ok_or("本机游戏档案已移除")?;
            let id = game
                .cloud_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or("本机未绑定云端存档")?;
            if game.cloud_dir.as_deref().unwrap_or(game_id) != key
                || config.games.iter().any(|(other_id, game)| {
                    other_id != game_id && game.cloud_id.as_deref() == Some(id)
                })
            {
                return Err("云端存档绑定或落点不一致".into());
            }
            id.to_owned()
        };
        let runner = self.sync_runner(settings)?;
        let version = ScopedVersion {
            stamp,
            digest,
            scope: scope.as_ref(),
        };
        let downloaded = self
            .prepare_empty_restore(&runner, settings, (key, &id), version, configured)
            .await
            .map_err(|(_, error)| error)?;
        check_cloud_latest(&runner, key, stamp)
            .await
            .map_err(|(_, error)| error)?;
        let save_root = match source {
            RestoreSource::Manual => {
                self.ensure_manual_restore_idle(game_id).await?;
                None
            }
            RestoreSource::Launch(root) => root,
        };
        self.apply_empty_restore(game_id, configured, save_root, version, downloaded)
            .await
    }

    pub(super) async fn prepare_empty_restore(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        (key, id): (&str, &str),
        version: ScopedVersion<'_>,
        configured: &[SaveTarget],
    ) -> Result<VerifiedVersion, Problem> {
        let targets = restore_targets(configured, version.scope).map_err(uncertain)?;
        if !sync::is_snapshot(version.stamp) {
            return Err(uncertain("云端索引缺少有效的存档版本"));
        }
        check_cloud_latest(runner, key, version.stamp).await?;
        let backend = self.background_backend(settings)?;
        let downloaded = read_version(&backend, key, id, version.stamp, version.digest).await?;
        downloaded.matches_scope(version.scope).map_err(uncertain)?;
        downloaded.matches_locations(&targets).map_err(uncertain)?;
        Ok(downloaded)
    }

    pub(super) async fn apply_empty_restore(
        &self,
        game_id: &str,
        configured: &[SaveTarget],
        save_root: Option<&SaveRoot>,
        version: ScopedVersion<'_>,
        downloaded: VerifiedVersion,
    ) -> Result<Vec<SaveTarget>, String> {
        // 再解析一次挂载引用，避免下载期间离线的磁盘被当作空目录。
        let current = {
            let config = self.config.read().await;
            let game = config.games.get(game_id).ok_or("本机游戏档案已移除")?;
            match save_root {
                Some(root) => sync::targets_with_root(game, root)?,
                None => sync::targets(game, &config)?,
            }
        };
        if current != configured || !archive::probe_local(configured)?.empty {
            return Err("本机存档位置或文件已经变化，未恢复云端存档".into());
        }
        let targets = restore_targets(configured, version.scope)?;
        downloaded.restore_empty(&targets)?;
        if let Some(scope) = version.scope {
            self.adopt_remote_scope(game_id, configured, scope).await?;
        }
        let mtime = archive::local_mtime_ms(&targets)?;
        baseline::save(
            game_id,
            &Baseline::new(version.stamp, version.digest, mtime).with_scope(version.scope.cloned()),
        )?;
        self.sync.digests.remember(game_id, version.digest, mtime);
        Ok(targets)
    }
}

pub(in crate::daemon::sync_rpc) fn restore_targets(
    configured: &[SaveTarget],
    scope: Option<&RootScope>,
) -> Result<Vec<SaveTarget>, String> {
    if let Some(scope) = scope {
        return scope.restrict_targets(configured);
    }
    if RootScope::from_targets(configured)?.is_some() {
        return Err("云端版本缺少可校验的根目录白名单".into());
    }
    Ok(configured.to_vec())
}

pub(in crate::daemon::sync_rpc) fn empty_save_outcome(
    game_id: &str,
    name: &str,
    targets: &[SaveTarget],
    action: &'static str,
    detail: &str,
) -> GameOutcome {
    GameOutcome::from_locations(
        game_id,
        name,
        targets
            .iter()
            .map(|target| LocationOutcome::new(target, action, detail))
            .collect(),
    )
}
