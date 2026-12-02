use super::{Daemon, launch_cloud::CloudNow, launch_report::decision_code};
use crate::sync::{
    archive, baseline,
    decision::{self, Decision, LocalState},
    root_scope::RootScope,
};

impl Daemon {
    /// 游戏已经开始运行：只读元数据，不读取内容或取回存档。
    pub(in crate::daemon) async fn settle_from_observation(&self, game_id: &str) {
        self.sync.launch_sync.forget(game_id);
        let settings = {
            let config = self.config.read().await;
            let eligible = config
                .games
                .get(game_id)
                .is_some_and(|game| game.sync_enabled && !game.save_paths.is_empty());
            if !config.sync.enabled || !eligible {
                return;
            }
            config.sync.clone()
        };
        let Ok((_, targets)) = self.sync_targets(game_id).await else {
            return;
        };
        let Ok(scope) = RootScope::from_targets(&targets) else {
            return;
        };
        let local = match archive::probe_local(&targets) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("{game_id}: 观测会话读不到本机存档状态: {error}");
                return;
            }
        };
        let old = baseline::load(game_id);
        let cloud = self.cloud_now(game_id, &settings).await;
        if local.empty && cloud != CloudNow::None {
            // 游戏已在运行，不能执行原本应在启动前进行的恢复，也不给本局退出上传授权。
            self.sync.launch_sync.block_empty_upload(game_id);
            return;
        }
        let verdict = decision::decide_scoped(
            &LocalState {
                mtime_ms: local.mtime_ms,
                digest: None,
            },
            scope.as_ref(),
            old.as_ref(),
            &cloud.state(),
            cloud.scope(),
        );
        // 已知带范围的云端没变：把本机内容核对延到游戏退出后，且退出仍强刷索引。
        let verify_on_exit = matches!(verdict, Decision::Confirm { .. })
            && old.as_ref().is_some_and(|old| {
                old.save_paths.is_some()
                    && old.save_paths.as_ref() == cloud.scope()
                    && cloud.digest() == Some(old.digest.as_str())
            });
        if verify_on_exit || matches!(verdict, Decision::Nothing | Decision::UploadLater) {
            self.sync.launch_sync.settle(game_id);
        }
        tracing::debug!("{game_id}: 观测会话的同步判定：{}", decision_code(&verdict));
    }
}
