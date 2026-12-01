use std::sync::Arc;

use tokio::time::Instant;

use super::*;
use crate::daemon::index_download::{ReadError, ReadMode, ReadResult};

impl Daemon {
    /// 调用方持目标读锁。请求可以取消，已经开始的下载继续完成；目标写锁在改配置前等待它。
    pub(in crate::daemon) async fn strict_index(
        &self,
        settings: &SyncConfig,
        mode: ReadMode,
    ) -> ReadResult {
        let signature = crate::sync::signature::of(settings)
            .ok_or_else(|| ReadError::Failed("云同步还没配齐：先填 bucket".into()))?;
        let mut download = self.index_download.clone().lock_owned().await;
        let now = Instant::now();
        let reusable = if mode == ReadMode::Automatic {
            match download.reuse(&signature, now) {
                Some(Err(error)) => return Err(error),
                Some(Ok(index)) => Some(index),
                None => None,
            }
        } else {
            None
        };
        // 本地配置或凭据未就绪时没有发出下载。配置修好后可立即首次请求。
        let runner = self.sync_runner(settings).and_then(|runner| {
            runner.ready().map_err(|error| error.to_string())?;
            Ok(runner)
        });
        let runner = match runner {
            Ok(runner) => runner,
            Err(error) => {
                let error = ReadError::Failed(error);
                if matches!(download.reuse(&signature, now), Some(Ok(_))) {
                    download.finish(signature, Err(error.clone()));
                }
                return Err(error);
            }
        };
        if let Some(index) = reusable {
            return Ok(index);
        }
        download.start(Instant::now());
        let daemon = self.clone_shares();
        tokio::spawn(async move {
            let result = daemon.fetch_strict_index(&signature, &runner).await;
            download.finish(signature, result.clone());
            result
        })
        .await
        .map_err(|error| ReadError::Failed(format!("读取云端索引失败：{error}")))?
    }

    async fn fetch_strict_index(&self, signature: &str, runner: &Runner) -> ReadResult {
        let index = tokio::time::timeout(CHECK_TIMEOUT, runner.read_index_strict())
            .await
            .map_err(|_| ReadError::Failed("读取云端索引超时".into()))?
            .map_err(|error| ReadError::Failed(error.to_string()))?;
        Ok(Arc::new(self.remember_index(signature, index)))
    }

    pub(in crate::daemon::sync_rpc) async fn remember_strict_publication(
        &self,
        settings: &SyncConfig,
        index: &CloudIndex,
    ) {
        if let Some(signature) = crate::sync::signature::of(settings) {
            let mut download = self.index_download.lock().await;
            let published = self.remember_index(&signature, Some(index.clone()));
            download.index_changed(&signature, Some(published));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::sync_rpc::ExitUpload;
    use crate::daemon::sync_rpc::launch_cloud::CloudNow;
    use crate::daemon::sync_rpc::tests::demo_config;
    use crate::secrets::{Keyring, SecretKey};
    use crate::sync::runner::testing::FakeRclone;

    #[tokio::test]
    async fn index_download_is_shared_by_startup_launch_and_gui_and_failure_blocks_authorization() {
        let fake = FakeRclone::new("daemon-index-download");
        let mut settings = fake.settings(0);
        settings.rclone_binary = fake.bin.display().to_string();
        settings.prefix = format!("test-{}", uuid::Uuid::new_v4());
        let remote = format!("kotori:bkt/{}/index/kotori-index.json", settings.prefix);
        fake.put(&remote, &serde_json::to_string(&CloudIndex::new()).unwrap());
        let mut config = demo_config();
        config.sync = settings.clone();
        let game = config.games.get_mut("demo").unwrap();
        game.game_dir = fake.dir.join("game");
        game.exe_path = game.game_dir.join("game.exe");
        std::fs::create_dir_all(game.game_dir.join("savedata")).unwrap();
        let keyring = Keyring::memory();
        let daemon = Daemon::with_keyring(config, keyring.clone());
        assert_eq!(daemon.cloud_now("demo", &settings).await, CloudNow::Unknown);
        assert!(fake.calls().is_empty());
        keyring.set(SecretKey::B2KeyId, "keyid123").unwrap();
        keyring.set(SecretKey::B2AppKey, "appkey456").unwrap();

        let ((), first_launch, first_gui) = tokio::join!(
            daemon.refresh_cached_index("测试启动"),
            daemon.cloud_now("demo", &settings),
            daemon.cloud_index_view(false),
        );
        assert_eq!(first_launch, CloudNow::None);
        assert!(first_gui.unwrap().index.is_some());
        assert_eq!(daemon.cloud_now("demo", &settings).await, CloudNow::None);
        assert!(daemon.cloud_index_view(false).await.unwrap().from_cache);
        let downloads = || fake.calls_matching("copyto").len();
        assert_eq!(downloads(), 1);

        fake.put(&remote, "broken index");
        let failed = daemon.cloud_index_view(true).await.unwrap();
        assert!(failed.from_cache && failed.refresh_error.is_some());
        assert_eq!(daemon.cloud_now("demo", &settings).await, CloudNow::Unknown);
        daemon.sync.launch_sync.settle("demo");
        assert!(
            matches!(daemon.sync_after_game_exit("demo").await, ExitUpload::Failed(error) if error.contains("云端索引无法确认"))
        );
        assert_eq!(downloads(), 2);

        fake.put(&remote, &serde_json::to_string(&CloudIndex::new()).unwrap());
        assert!(!daemon.cloud_index_view(true).await.unwrap().from_cache);
        assert_eq!(daemon.cloud_now("demo", &settings).await, CloudNow::None);
        assert_eq!(downloads(), 3);

        let signature = crate::sync::signature::of(&settings).unwrap();
        std::fs::remove_file(index_cache::path_in(&crate::config::data_dir(), &signature)).unwrap();
    }
}
