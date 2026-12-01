use super::*;
use crate::daemon::sync_rpc::tests::{call, demo_config};
use crate::sync::baseline::{self, Baseline};
use crate::sync::runner::testing::FakeRclone;

#[tokio::test]
async fn manual_and_exit_upload_preserve_the_previous_backup_until_publication() {
    for on_exit in [false, true] {
        let fake = FakeRclone::new("upload-publication");
        let id = format!("upload-{}", uuid::Uuid::new_v4());
        let mut config = demo_config();
        config.sync = fake.settings(1);
        config.sync.prefix = id.clone();
        config.sync.rclone_binary = fake.bin.display().to_string();
        let mut game = config.games.remove("demo").unwrap();
        game.game_dir = fake.dir.join("game");
        game.exe_path = game.game_dir.join("game.exe");
        game.save_paths
            .push(crate::config::SavePath::inferred("second-save"));
        std::fs::create_dir_all(game.game_dir.join("savedata")).unwrap();
        std::fs::write(&game.exe_path, b"demo executable").unwrap();
        std::fs::write(game.game_dir.join("savedata/slot.sav"), b"new save").unwrap();
        let second = game.game_dir.join("second-save");
        config.games.insert(id.clone(), game);
        let settings = config.sync.clone();
        let config_path = fake.dir.join("config.toml");
        crate::config::save_to(&config_path, &config).unwrap();
        let daemon = Daemon::with_keyring(config, fake.keyring()).with_config_path(config_path);

        let old_stamp = "20260101T000000Z";
        let previous = Baseline::new(old_stamp, "a".repeat(64), 1);
        baseline::save(&id, &previous).unwrap();
        let old_remote = format!("kotori:bkt/{id}/games/{id}/{old_stamp}.zip");
        fake.put(&old_remote, "old package");
        let packages = || {
            std::fs::read_dir(fake.bucket_path(&format!("kotori:bkt/{id}/games/{id}")))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
                .count()
        };
        let sync = async || {
            if on_exit {
                daemon.sync.launch_sync.settle(&id);
                match daemon.sync_after_game_exit(&id).await {
                    ExitUpload::Uploaded => Ok(()),
                    ExitUpload::Failed(error) => Err(error),
                    outcome => panic!("{outcome:?}"),
                }
            } else {
                let response = call(&daemon, "sync.now", &json!({ "id": id }).to_string()).await;
                match response["result"]["ok"].as_bool() {
                    Some(true) => Ok(()),
                    Some(false) => Err(response["result"]["games"][0]["error"]
                        .as_str()
                        .unwrap()
                        .to_string()),
                    None => panic!("{response}"),
                }
            }
        };

        assert!(sync().await.unwrap_err().contains("second-save"));
        assert_eq!(packages(), 1);
        assert_eq!(baseline::load(&id), Some(previous.clone()));

        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("slot.sav"), b"second save").unwrap();
        let main_index = sync::index_main_path(&settings);
        fake.fail_on(&main_index);
        let error = sync().await.unwrap_err();
        assert!(error.contains("发布云端索引失败"), "{error}");
        assert_eq!(packages(), 2);
        assert_eq!(
            std::fs::read_to_string(fake.bucket_path(&old_remote)).unwrap(),
            "old package"
        );
        assert_eq!(baseline::load(&id), Some(previous));
        assert!(fake.calls_matching("deletefile").is_empty());
        assert!(!fake.remote_exists(&main_index));
        assert_eq!(
            std::fs::read_dir(fake.bucket_path(&sync::index_log_path(&settings)))
                .unwrap()
                .count(),
            1
        );

        std::fs::remove_file(fake.dir.join("fail")).unwrap();
        if on_exit {
            // 模拟失败后用户主动刷新，避免等待自动下载的限频窗口。
            daemon
                .strict_index(&settings, ReadMode::Force)
                .await
                .unwrap();
        }
        sync().await.unwrap();
        assert_eq!(packages(), 1);
        assert!(!fake.remote_exists(&old_remote));
        let baseline = baseline::load(&id).unwrap();
        let index = daemon
            .sync_runner(&settings)
            .unwrap()
            .read_index_strict()
            .await
            .unwrap()
            .unwrap();
        let entry = &index.games[0];
        assert_eq!(entry.latest.as_deref(), Some(baseline.stamp.as_str()));
        assert_eq!(
            entry.latest_digest.as_deref(),
            Some(baseline.digest.as_str())
        );
        assert_eq!(entry.versions, 1);
        let remote = format!("kotori:bkt/{id}/games/{id}/{}.zip", baseline.stamp);
        let manifest =
            sync::archive::extract(&fake.bucket_path(&remote), &fake.dir.join("restored")).unwrap();
        assert_eq!(manifest.digest.as_deref(), Some(baseline.digest.as_str()));
        assert_eq!(manifest.locations.len(), 2);

        baseline::remove(&id);
        let signature = sync::signature::of(&settings).unwrap();
        std::fs::remove_file(sync::index_cache::path_in(
            &crate::config::data_dir(),
            &signature,
        ))
        .unwrap();
    }
}
