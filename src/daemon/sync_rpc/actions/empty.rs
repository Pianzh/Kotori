use super::{Daemon, GameOutcome, RESTORE_TIMEOUT, SyncConfig};
use crate::daemon::index_download::ReadMode;
use crate::daemon::sync_rpc::background::transfer::empty_restore::{
    RestoreSource, empty_save_outcome,
};
use crate::daemon::sync_rpc::launch_cloud::CloudNow;
use crate::scale::ScaleEngine;
use crate::sync::SaveTarget;

impl Daemon {
    pub(super) async fn sync_now_empty(
        &self,
        settings: &SyncConfig,
        game_id: &str,
        name: &str,
        targets: &[SaveTarget],
    ) -> GameOutcome {
        let result = async {
            let Some(id) = self.cloud_id_of(game_id).await? else {
                return Ok(None);
            };
            let view = self
                .strict_index(settings, ReadMode::Force)
                .await
                .map_err(|e| e.to_string())?;
            let cloud = CloudNow::from_index(view.index.as_ref(), Some(&id));
            if cloud == CloudNow::None {
                return Ok(None);
            }
            self.ensure_manual_restore_idle(game_id).await?;
            self.restore_empty_from_cloud(game_id, settings, targets, RestoreSource::Manual, &cloud)
                .await
                .map(Some)
        };
        match tokio::time::timeout(RESTORE_TIMEOUT, result).await {
            Ok(Ok(Some(installed))) => empty_save_outcome(
                game_id,
                name,
                &installed,
                "pulled",
                "本机没有存档文件，已取回云端存档",
            ),
            Ok(Ok(None)) => empty_save_outcome(
                game_id,
                name,
                targets,
                "skipped",
                "本机没有存档文件，云端没有已绑定的存档版本",
            ),
            Ok(Err(error)) => GameOutcome::failed(game_id, name, error),
            Err(_) => GameOutcome::failed(game_id, name, "恢复云端存档超时"),
        }
    }

    pub(in crate::daemon::sync_rpc) async fn ensure_manual_restore_idle(
        &self,
        game_id: &str,
    ) -> Result<(), String> {
        let running = "游戏正在运行，退出后才能恢复云端存档";
        let (exe, watch_name) = {
            let config = self.config.read().await;
            let game = config.games.get(game_id).ok_or("本机游戏档案已移除")?;
            (game.resolved_exe()?, game.watch_name())
        };
        if self.engine.list_sessions().await.iter().any(|session| {
            session.game_id.as_deref() == Some(game_id)
                || session
                    .exe_path
                    .as_deref()
                    .is_some_and(|path| crate::util::same_file(path, &exe))
        }) {
            return Err(running.into());
        }
        // 前台同步持有调度锁，外部进程可能已经启动、但尚未来得及登记观测会话。
        let snapshot = tokio::task::spawn_blocking(move || {
            let snapshot = crate::process::Snapshot::take();
            if !snapshot.readable() {
                return Err("读不到进程表，无法确认游戏已退出".into());
            }
            let exe_name = exe.file_name().map(|name| name.to_string_lossy());
            if [watch_name.as_deref(), exe_name.as_deref()]
                .into_iter()
                .flatten()
                .any(|name| snapshot.matches_exe(name, &exe))
            {
                return Err(running.into());
            }
            Ok(())
        });
        snapshot
            .await
            .map_err(|error| format!("检查游戏运行状态失败：{error}"))?
    }
}
