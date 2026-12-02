use serde_json::json;

use super::*;

impl Daemon {
    pub(super) async fn rpc_daemon_log(&self) -> Result<Value, String> {
        let text = tokio::task::spawn_blocking(|| {
            crate::logs::KotoriLog::Daemon.tail(crate::logs::startup_dir())
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("读取守护进程日志失败：{error}"))?;
        Ok(json!({ "text": text }))
    }

    #[cfg(unix)]
    pub(super) async fn launch_log_dir(&self) -> PathBuf {
        let config = self.config_path.read().await;
        config
            .parent()
            .map(|parent| parent.join("logs"))
            .unwrap_or_else(crate::config::log_dir)
    }

    pub(super) async fn rpc_game_launch_log(&self, id: &str) -> Result<Value, String> {
        if !self.config.read().await.games.contains_key(id) {
            return Err("配置中找不到这款游戏".into());
        }
        #[cfg(unix)]
        {
            let dir = self.launch_log_dir().await;
            let id = id.to_owned();
            let text = tokio::task::spawn_blocking(move || crate::logs::launch::latest(&dir, &id))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| format!("读取 Wine 启动日志失败：{error}"))?;
            Ok(json!({ "supported": true, "text": text }))
        }
        #[cfg(windows)]
        Ok(json!({ "supported": false }))
    }
}
