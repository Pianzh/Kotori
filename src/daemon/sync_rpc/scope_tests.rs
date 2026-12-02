use std::{fs, path::Path};

use super::*;
use crate::config::{Config, RootSaveRule, SavePath};
use crate::daemon::index_download::ReadMode;
use crate::daemon::sync_rpc::{
    ExitUpload,
    tests::{call, demo_config},
};
use crate::sync::runner::testing::FakeRclone;
use serde_json::json;

fn whitelist(files: &[&str]) -> SavePath {
    SavePath::root_whitelist(
        files
            .iter()
            .map(|path| RootSaveRule::File {
                path: (*path).into(),
            })
            .collect(),
    )
    .unwrap()
}

fn install(root: &Path, game: &mut crate::config::GameConfig) {
    game.game_dir = root.to_path_buf();
    game.exe_path = root.join("root-scope-fixture.exe");
    fs::create_dir_all(root).unwrap();
    fs::write(&game.exe_path, b"same exe on both machines").unwrap();
    fs::write(root.join("current.sav"), b"initial").unwrap();
    fs::write(root.join("retired.sav"), b"keep me").unwrap();
}

fn daemon(fake: &FakeRclone, config: Config, file: &str) -> Daemon {
    let path = fake.dir.join(file);
    crate::config::save_to(&path, &config).unwrap();
    Daemon::with_keyring(config, fake.keyring()).with_config_path(path)
}

#[tokio::test]
async fn a_rule_change_is_published_then_verified_on_a_second_daemon() {
    let fake = FakeRclone::new("scope-reconcile");
    let a = format!("scope-a-{}", uuid::Uuid::new_v4().simple());
    let b = format!("scope-b-{}", uuid::Uuid::new_v4().simple());
    let mut config = demo_config();
    config.sync = fake.settings(1);
    config.sync.rclone_binary = fake.bin.display().to_string();
    let mut game = config.games.remove("demo").unwrap();
    let root_a = fake.dir.join("a");
    let root_b = fake.dir.join("b");
    install(&root_a, &mut game);
    game.save_paths = vec![whitelist(&["current.sav", "retired.sav"])];
    config.games.insert(a.clone(), game);
    let first = daemon(&fake, config, "a.toml");
    let reply = call(&first, "sync.now", &json!({ "id": a }).to_string()).await;
    assert_eq!(reply["result"]["ok"], true, "{reply}");
    let previous = baseline::load(&a).unwrap();

    let mut second_config = first.config.read().await.clone();
    let mut game = second_config.games.remove(&a).unwrap();
    game.cloud_dir = Some(a.clone());
    install(&root_b, &mut game);
    second_config.games.insert(b.clone(), game);
    let second = daemon(&fake, second_config, "b.toml");
    let report = second.sync_pull_before_launch(&b, None).await.unwrap();
    assert_eq!(report["decision"], "adopt_baseline", "{report}");
    assert_eq!(report["settled"], true, "{report}");
    let old_second = baseline::load(&b).unwrap();

    first
        .mutate_config(|config| {
            config.games.get_mut(&a).unwrap().save_paths = vec![whitelist(&["current.sav"])];
            Ok(serde_json::Value::Null)
        })
        .await
        .unwrap();
    assert_eq!(baseline::load(&a), Some(previous.clone()));
    let report = first.sync_pull_before_launch(&a, None).await.unwrap();
    assert_eq!(report["decision"], "upload_later", "{report}");
    fs::write(root_a.join("current.sav"), b"new from a").unwrap();
    assert!(matches!(
        first.sync_after_game_exit(&a).await,
        ExitUpload::Uploaded
    ));
    assert_eq!(
        fake.package_names(&a).len(),
        2,
        "scope changes preserve old packages"
    );
    assert_eq!(fs::read(root_a.join("retired.sav")).unwrap(), b"keep me");

    let settings = second.config.read().await.sync.clone();
    second
        .strict_index(&settings, ReadMode::Force)
        .await
        .unwrap();
    fs::write(root_b.join("retired.sav"), b"edited on b").unwrap();
    let report = second.sync_pull_before_launch(&b, None).await.unwrap();
    assert_eq!(report["ask"]["kind"], "both_changed", "{report}");
    assert_eq!(baseline::load(&b), Some(old_second));
    assert_eq!(fs::read(root_b.join("current.sav")).unwrap(), b"initial");

    fs::write(root_b.join("retired.sav"), b"keep me").unwrap();
    let report = second.sync_pull_before_launch(&b, None).await.unwrap();
    assert_eq!(report["decision"], "pull", "{report}");
    assert_eq!(report["settled"], true, "{report}");
    assert_eq!(
        second.config.read().await.games[&b].save_paths,
        vec![whitelist(&["current.sav"])]
    );
    assert_eq!(fs::read(root_b.join("current.sav")).unwrap(), b"new from a");
    assert_eq!(fs::read(root_b.join("retired.sav")).unwrap(), b"keep me");
    assert_eq!(
        baseline::load(&b).unwrap().save_paths,
        baseline::load(&a).unwrap().save_paths
    );

    let after_pull = baseline::load(&b).unwrap();
    let report = second
        .rpc_sync_restore(&b, Some(&previous.stamp))
        .await
        .unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(baseline::load(&b), Some(after_pull));
    assert_eq!(fs::read(root_b.join("current.sav")).unwrap(), b"initial");
    assert_eq!(fs::read(root_b.join("retired.sav")).unwrap(), b"keep me");
    assert_eq!(
        second.config.read().await.games[&b].save_paths,
        vec![whitelist(&["current.sav"])]
    );

    baseline::remove(&a);
    baseline::remove(&b);
}
