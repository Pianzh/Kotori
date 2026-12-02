use super::Daemon;
use super::launch_cloud::CloudNow;
use super::launch_report::LaunchReport;
use crate::config::SyncConfig;
use crate::scale::ScaleEngine;
use crate::sync::archive;
use crate::sync::baseline::{self, Baseline};
use crate::sync::{self, SaveTarget, root_scope::RootScope};
use crate::sync::{decision::CloudState, runner::GameOutcome};

#[derive(Clone, Copy)]
pub(super) struct ScopedVersion<'a> {
    pub(super) stamp: &'a str,
    pub(super) digest: &'a str,
    pub(super) scope: Option<&'a RootScope>,
}

#[derive(Default)]
pub(super) struct ScopedConflicts(
    std::sync::Mutex<std::collections::HashMap<String, ScopedConflict>>,
);

struct ScopedConflict {
    cloud: CloudNow,
    targets: Vec<SaveTarget>,
    keep_local: bool,
}

impl ScopedConflicts {
    pub(super) fn expected(&self, game_id: &str) -> Option<CloudNow> {
        self.0
            .lock()
            .ok()?
            .get(game_id)
            .map(|choice| choice.cloud.clone())
    }

    fn matches_targets(&self, game_id: &str, targets: &[SaveTarget]) -> bool {
        self.0.lock().is_ok_and(|conflicts| {
            conflicts
                .get(game_id)
                .is_some_and(|choice| choice.targets == targets)
        })
    }
    pub(super) fn offer(&self, game_id: &str, cloud: CloudNow, targets: &[SaveTarget]) {
        if let Ok(mut conflicts) = self.0.lock() {
            conflicts.insert(
                game_id.into(),
                ScopedConflict {
                    cloud,
                    targets: targets.to_vec(),
                    keep_local: false,
                },
            );
        }
    }

    pub(super) fn keep_local(&self, game_id: &str) {
        if let Ok(mut conflicts) = self.0.lock()
            && let Some(conflict) = conflicts.get_mut(game_id)
        {
            conflict.keep_local = true;
        }
    }

    pub(super) fn upload_allowed(
        &self,
        game_id: &str,
        cloud: &CloudNow,
        targets: &[SaveTarget],
    ) -> bool {
        self.0.lock().is_ok_and(|conflicts| {
            conflicts.get(game_id).is_some_and(|choice| {
                choice.keep_local && choice.cloud == *cloud && choice.targets == targets
            })
        })
    }

    pub(super) fn forget(&self, game_id: &str) {
        if let Ok(mut conflicts) = self.0.lock() {
            conflicts.remove(game_id);
        }
    }

    pub(super) fn clear(&self) {
        if let Ok(mut conflicts) = self.0.lock() {
            conflicts.clear();
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ScopePull<'a> {
    Verify,
    Reconcile(&'a Baseline),
}

impl Daemon {
    pub(super) async fn restore_scoped_conflict(
        &self,
        game_id: &str,
        name: &str,
        settings: &SyncConfig,
        targets: &[SaveTarget],
    ) -> Result<Option<GameOutcome>, String> {
        let Some(expected) = self.sync.launch_sync.scoped_conflicts.expected(game_id) else {
            return Ok(None);
        };
        if !self
            .sync
            .launch_sync
            .scoped_conflicts
            .matches_targets(game_id, targets)
        {
            return Err("本机存档配置已变化，请重新核对再选择用云端版本".into());
        }
        if self
            .engine
            .list_sessions()
            .await
            .iter()
            .any(|session| session.game_id.as_deref() == Some(game_id))
        {
            return Err("游戏正在运行，退出后才能用云端版本覆盖本机存档".into());
        }
        let fresh = self
            .read_launch_cloud(
                game_id,
                settings,
                crate::daemon::index_download::ReadMode::Force,
            )
            .await;
        if fresh != expected {
            return Err("云端存档已变化，请重新核对再选择用云端版本".into());
        }
        let (
            CloudState::Known {
                stamp,
                digest: Some(digest),
            },
            Some(scope),
        ) = (fresh.state(), fresh.scope())
        else {
            return Err("无法确认云端白名单，请先核对本机存档配置".into());
        };
        let installed = scope.restrict_targets(targets)?;
        let runner = self.sync_runner(settings)?;
        let key = self.cloud_key_of(game_id).await?;
        let id = self
            .cloud_id_of(game_id)
            .await?
            .ok_or("本机未绑定云端存档")?;
        let outcome = runner
            .restore_scoped(game_id, name, &key, &installed, &id, (stamp, digest, scope))
            .await;
        self.sync.remember(game_id, "恢复", &outcome);
        if !outcome.ok {
            return Ok(Some(outcome));
        }
        if archive::local_digest(&installed)?.as_str() != digest {
            return Err("恢复后的文件与云端版本不一致；未更新白名单和基线".into());
        }
        self.adopt_remote_scope(game_id, targets, scope).await?;
        self.record_scoped_baseline(game_id, &installed, stamp, digest, scope)?;
        self.sync.launch_sync.forget(game_id);
        Ok(Some(outcome))
    }

    pub(super) async fn reconcile_scoped_launch(
        &self,
        game_id: &str,
        settings: &SyncConfig,
        configured: &[SaveTarget],
        version: ScopedVersion<'_>,
        mode: ScopePull<'_>,
    ) -> LaunchReport {
        let operation = if matches!(mode, ScopePull::Verify) {
            "adopt_baseline"
        } else {
            "pull"
        };
        let result = async {
            let runner = self.sync_runner(settings)?;
            let key = self.cloud_key_of(game_id).await?;
            let id = self
                .cloud_id_of(game_id)
                .await?
                .ok_or("本机未绑定云端存档")?;
            let scope = version.scope.ok_or("云端版本缺少根目录白名单")?;
            let pull = self.pull_scoped_version(
                &runner,
                settings,
                (&key, &id),
                &version,
                configured,
                mode,
            );
            let targets = tokio::time::timeout(super::PULL_TIMEOUT, pull)
                .await
                .map_err(|_| "核对云端白名单版本超时")??;
            self.adopt_remote_scope(game_id, configured, scope).await?;
            self.record_scoped_baseline(game_id, &targets, version.stamp, version.digest, scope)
        }
        .await;
        match result {
            Ok(()) => {
                LaunchReport::settled(operation, "云端存档白名单及内容已校验，本机与云端一致")
            }
            Err(error) => LaunchReport::unsettled(operation, error),
        }
    }

    fn record_scoped_baseline(
        &self,
        game_id: &str,
        targets: &[SaveTarget],
        stamp: &str,
        digest: &str,
        scope: &RootScope,
    ) -> Result<(), String> {
        let mtime = archive::local_mtime_ms(targets)?;
        baseline::save(
            game_id,
            &Baseline::new(stamp, digest, mtime).with_scope(Some(scope.clone())),
        )?;
        self.sync.digests.remember(game_id, digest, mtime);
        Ok(())
    }

    /// Commit only a verified narrowing. Reject concurrent local edits and a moved game root.
    pub(super) async fn adopt_remote_scope(
        &self,
        game_id: &str,
        configured: &[SaveTarget],
        remote: &RootScope,
    ) -> Result<(), String> {
        let local = RootScope::from_targets(configured)?;
        if local.as_ref() == Some(remote) {
            return Ok(());
        }
        let _ = remote.restrict_targets(configured)?;
        self.mutate_config(|config| {
            let game = config.games.get(game_id).ok_or("本机游戏档案已移除")?;
            if sync::targets(game, config)? != configured {
                return Err("本机存档设置已改变，未接受云端白名单".into());
            }
            let save = crate::config::SavePath::root_whitelist(remote.rules().to_vec())?;
            config.games.get_mut(game_id).unwrap().save_paths = vec![save];
            Ok(serde_json::Value::Null)
        })
        .await?;
        self.sync.digests.forget(game_id);
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[path = "scope_tests.rs"]
mod tests;
