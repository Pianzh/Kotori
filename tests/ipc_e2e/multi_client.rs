//! 两个客户端共用一个 daemon：一边写，另一边立刻读得到。
//!
//! 每次 RPC 使用独立的 socket 连接。状态轮询和手动刷新读本机缓存时不应调用 rclone。

use serde_json::json;

use crate::fixture::Fixture;
use crate::helpers::rclone_calls;

fn config_revision(fixture: &Fixture) -> u64 {
    fixture.rpc("daemon.status", json!({}))["result"]["ui_revisions"]["config"]
        .as_u64()
        .expect("daemon.status 缺少 ui_revisions.config")
}

fn assert_game_name(fixture: &Fixture, id: &str, name: &str) {
    let reply = fixture.rpc("game.list", json!({}));
    let game = reply["result"]["games"]
        .as_array()
        .unwrap()
        .iter()
        .find(|game| game["id"] == id)
        .expect("第二个客户端查不到该游戏");
    assert_eq!(game["name"], name, "{game}");
}

#[test]
fn another_client_sees_changes_and_local_reads_stay_offline() {
    let mut fixture = Fixture::new("multi-client");
    fixture.enable_fake_sync(true);

    fixture.start();

    let game_dir = fixture.dir.join("SecondClient");
    std::fs::create_dir_all(&game_dir).unwrap();
    let exe = game_dir.join("game.exe");
    std::fs::write(&exe, b"probe").unwrap();

    let before = config_revision(&fixture);

    // 客户端 B：另一条连接、另一次会话，建一款游戏。
    let created = fixture.rpc(
        "game.create",
        json!({ "name": "Client B Game", "exe_path": exe, "game_dir": game_dir }),
    );
    assert_eq!(created["result"]["id"], "client-b-game", "{created}");
    let after_create = config_revision(&fixture);
    assert!(
        after_create > before,
        "建游戏没让 config revision 前进: {before} -> {after_create}"
    );

    // 客户端 A 再读：看到的就是 B 刚写下去的那一条，不是它自己的缓存。
    assert_game_name(&fixture, "client-b-game", "Client B Game");

    // 客户端 B 改名：版本号继续涨，A 再读回的是新名字。
    let updated = fixture.rpc(
        "game.update",
        json!({ "id": "client-b-game", "name": "Renamed By B", "exe_path": exe }),
    );
    assert_eq!(updated["result"]["success"], true, "{updated}");
    let after_update = config_revision(&fixture);
    assert!(
        after_update > after_create,
        "改名没让 config revision 前进: {after_create} -> {after_update}"
    );
    assert_game_name(&fixture, "client-b-game", "Renamed By B");

    // 先确认测试桶确实可读，并等这一次下载完成，再开始计数。
    let credentials = fixture.rpc(
        "sync.set_credentials",
        json!({"key_id": "id", "app_key": "key"}),
    );
    assert!(credentials.get("error").is_none(), "{credentials}");
    let fetched = fixture.rpc("sync.cloud_list", json!({"refresh": true}));
    assert_eq!(fetched["result"]["from_cache"], false, "{fetched}");
    let calls_before = rclone_calls(&fixture).len();
    assert!(calls_before > 0);
    for _ in 0..3 {
        let status = fixture.rpc("daemon.status", json!({}));
        assert_eq!(status["result"]["running"], true, "{status}");
        let cached = fixture.rpc("sync.cloud_cache", json!({}));
        assert_eq!(cached["result"]["from_cache"], true, "{cached}");
    }
    assert_eq!(
        rclone_calls(&fixture).len(),
        calls_before,
        "读本机状态打网络了: {:?}",
        rclone_calls(&fixture)
    );
}
