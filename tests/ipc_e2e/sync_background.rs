//! 经 Unix RPC 驱动空闲游戏的后台对账，假 rclone 把真正的存档包写入临时桶。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::{cloud_packages, rclone_calls, wait_until};
use crate::sync_launch::{baseline_bytes, fingerprint_of, make_game_with_exe};

const EXE: &[u8] = b"\x7fELF same game on both background test machines";
const COMMON: &[u8] = b"common save";
const LOCAL_UPDATE: &[u8] = b"local save update";
const REMOTE_UPDATE: &[u8] = b"remote save update";

fn add_game(fixture: &Fixture, name: &str) -> (String, PathBuf) {
    let demo = fixture.rpc(
        "game.update",
        json!({ "id": "demo", "sync_enabled": false }),
    );
    assert_eq!(demo["result"]["success"], true, "{demo}");
    // 后台按进程名排除正在运行的游戏，避免撞到其他 IPC 测试正在跑的 game.exe。
    let (id, saves, _) = make_game_with_exe(fixture, name, "background-sync-fixture.exe", EXE);
    assert_ready(fixture);
    (id, saves.join("save.dat"))
}

fn assert_ready(fixture: &Fixture) {
    let status = fixture.rpc("sync.status", json!({}));
    assert_eq!(status["result"]["ready"], true, "{status}");
    assert_eq!(
        status["result"]["rclone"],
        json!(fixture.dir.join("bin/rclone")),
        "{status}"
    );
}

fn upload(fixture: &Fixture, id: &str) {
    let response = fixture.rpc("sync.now", json!({ "id": id }));
    assert_eq!(response["result"]["ok"], true, "{response}");
}

pub(crate) fn stop(fixture: &mut Fixture) {
    let shutdown = fixture.rpc("daemon.shutdown", json!({}));
    assert_eq!(shutdown["result"]["success"], true, "{shutdown}");
    assert!(
        fixture.wait_for_exit(Duration::from_secs(10)),
        "{}",
        fixture.logs()
    );
}

/// 每种云端状态用独立的 daemon 验证，保留配对和基线，隔离自动索引的限频窗口。
fn cold_scan_fixture(source: &Fixture, tag: &str) -> Fixture {
    let mut fixture = Fixture::new(tag);
    fixture.enable_fake_sync(true);
    fixture.share_bucket_with(source);
    fs::copy(&source.config, &fixture.config).unwrap();
    let baseline_dir = fixture.dir.join("data/sync-baseline");
    fs::create_dir_all(&baseline_dir).unwrap();
    for file in fs::read_dir(source.dir.join("data/sync-baseline")).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), baseline_dir.join(file.file_name())).unwrap();
    }

    fixture.start();
    let credentials = fixture.rpc(
        "sync.set_credentials",
        json!({ "key_id": "id", "app_key": "key" }),
    );
    assert_eq!(credentials["result"]["stored"], true, "{credentials}");
    assert_ready(&fixture);
    fixture
}

fn paired_game(tag: &str) -> (Fixture, String, PathBuf, PathBuf) {
    let mut fixture = Fixture::new(tag);
    let remote = fixture.enable_fake_sync(true);
    fixture.start();
    assert_background(&fixture, true);
    let (id, save) = add_game(&fixture, "Background Game");
    fs::write(&save, COMMON).unwrap();
    upload(&fixture, &id);
    assert_eq!(cloud_packages(&package_dir(&remote, &id)).len(), 1);
    assert!(!baseline_bytes(&fixture).is_empty());
    (fixture, id, save, remote)
}

fn package_dir(remote: &Path, id: &str) -> PathBuf {
    remote.join("games").join(id)
}

fn assert_published_baseline(fixture: &Fixture, remote: &Path, id: &str, package: &str) {
    let stamp = package.strip_suffix(".zip").unwrap();
    let baseline: Value = serde_json::from_slice(&baseline_bytes(fixture)).unwrap();
    let index: Value =
        serde_json::from_slice(&fs::read(remote.join("index/kotori-index.json")).unwrap()).unwrap();
    let game = index["games"]
        .as_array()
        .unwrap()
        .iter()
        .find(|game| game["cloud_key"] == id)
        .unwrap_or_else(|| panic!("云端索引缺少 {id}：{index}"));
    assert_eq!(game["latest"], stamp, "{game}");
    assert_eq!(baseline["stamp"], stamp, "{baseline}");
    assert!(game["latest_digest"].is_string(), "{game}");
    assert_eq!(baseline["digest"], game["latest_digest"], "{baseline}");
}

fn set_background(fixture: &Fixture, enabled: bool) {
    let response = fixture.rpc(
        "sync.set_settings",
        json!({ "background_auto_sync": enabled }),
    );
    assert_eq!(
        response["result"]["settings"]["background_auto_sync"], enabled,
        "{response}"
    );
    assert_background(fixture, enabled);
}

fn assert_background(fixture: &Fixture, enabled: bool) {
    let status = fixture.rpc("sync.status", json!({}));
    assert_eq!(
        status["result"]["background_auto_sync"], enabled,
        "{status}"
    );
    assert_eq!(
        status["result"]["settings"]["background_auto_sync"], enabled,
        "{status}"
    );
}

fn request_scan(fixture: &Fixture, id: &str, enabled: bool) {
    let focus = fixture.rpc("sync.background_focus", json!({ "id": id }));
    assert_eq!(focus["result"]["prioritized"], enabled, "{focus}");
    let start = fixture.rpc("sync.background_start", json!({}));
    assert_eq!(start["result"]["queued"], enabled, "{start}");
    if !enabled {
        let status = fixture.rpc("sync.status", json!({}));
        assert_eq!(
            status["result"]["background_sync"]["running"], false,
            "{status}"
        );
    }
}

pub(crate) fn finish_scan(fixture: &Fixture, id: &str) -> Value {
    request_scan(fixture, id, true);
    let mut background = Value::Null;
    assert!(
        wait_until(Duration::from_secs(10), || {
            let status = fixture.rpc("sync.status", json!({}));
            background = status["result"]["background_sync"].clone();
            background["running"] == false
        }),
        "后台扫描没有结束：{background}"
    );
    background["issues"].clone()
}

fn assert_no_package_transfers(fixture: &Fixture, since: usize) {
    let calls = rclone_calls(fixture);
    assert!(
        calls[since..]
            .iter()
            .all(|call| !(call.contains("/games/") && call.contains(".zip"))),
        "本轮不应传输存档包：{:?}",
        &calls[since..]
    );
}

fn broken_delta(remote: &Path) -> PathBuf {
    // 名字合法且尚未合并。宽松读取会跳过它，后台必须拒绝使用这份不完整的索引。
    let path = remote.join("index/log/background-test-20261129T000000123Z.json");
    fs::write(&path, b"{broken index delta").unwrap();
    path
}

fn assert_strict_index_refusal(fixture: &Fixture, id: &str, delta: &Path) {
    let issues = finish_scan(fixture, id);
    assert_eq!(issues[0]["id"], id, "{issues}");
    assert_eq!(issues[0]["kind"], "failed", "{issues}");
    let name = delta.file_name().unwrap().to_str().unwrap();
    assert!(
        rclone_calls(fixture).iter().any(|call| call.contains(name)),
        "后台必须实际读取新增的索引增量：{issues}"
    );
    assert_no_package_transfers(fixture, 0);
}

#[test]
fn background_setting_survives_restart_and_blocks_save_transfers_while_disabled() {
    let (mut fixture, id, save, remote) = paired_game("background-setting");
    let packages = package_dir(&remote, &id);
    let initial = cloud_packages(&packages);
    let baseline = baseline_bytes(&fixture);
    set_background(&fixture, false);
    fs::write(&save, LOCAL_UPDATE).unwrap();
    let local = fingerprint_of(&save);

    let before = rclone_calls(&fixture).len();
    request_scan(&fixture, &id, false);
    stop(&mut fixture);
    assert_no_package_transfers(&fixture, before);

    fixture.start();
    assert_ready(&fixture);
    assert_background(&fixture, false);
    request_scan(&fixture, &id, false);
    assert_no_package_transfers(&fixture, before);
    assert_eq!(fingerprint_of(&save), local);
    assert_eq!(baseline_bytes(&fixture), baseline);
    assert_eq!(cloud_packages(&packages), initial);

    set_background(&fixture, true);
    stop(&mut fixture);
    let delta = broken_delta(&remote);
    {
        let blocked = cold_scan_fixture(&fixture, "background-upload-bad-index");
        assert_strict_index_refusal(&blocked, &id, &delta);
        assert_eq!(cloud_packages(&packages), initial);
        assert_eq!(baseline_bytes(&blocked), baseline);
    }
    fs::remove_file(delta).unwrap();

    let recovered = cold_scan_fixture(&fixture, "background-upload-recovered");
    assert_eq!(finish_scan(&recovered, &id), json!([]));
    let uploaded = cloud_packages(&packages);
    assert_eq!(uploaded.len(), 2, "{uploaded:?}");
    assert_eq!(uploaded[0], initial[0], "{uploaded:?}");
    assert_published_baseline(&recovered, &remote, &id, &uploaded[1]);
    assert_eq!(fingerprint_of(&save), local);
}

#[test]
fn background_conflict_preserves_both_sides_until_a_strict_pull_is_safe() {
    let (mut fixture, id, save, remote) = paired_game("background-conflict");
    let mut peer = Fixture::new("background-conflict-peer");
    peer.enable_fake_sync(true);
    peer.share_bucket_with(&fixture);
    peer.start();
    let (peer_id, peer_save) = add_game(&peer, "Background Peer");
    fs::write(peer_save, REMOTE_UPDATE).unwrap();
    upload(&peer, &peer_id);

    let packages = package_dir(&remote, &id);
    let names = cloud_packages(&packages);
    assert_eq!(names.len(), 2, "第二台机器应上传到同一云端身份：{names:?}");
    let cloud = fingerprint_of(&packages.join(&names[1]));
    let index = remote.join("index/kotori-index.json");
    let published = fs::read(&index).unwrap();
    let baseline = baseline_bytes(&fixture);

    // 此时只有云端前进。关闭后台时，这个正常可取回的版本也不能被下载。
    set_background(&fixture, false);
    let common = fingerprint_of(&save);
    let before = rclone_calls(&fixture).len();
    request_scan(&fixture, &id, false);
    assert_no_package_transfers(&fixture, before);
    assert_eq!(fingerprint_of(&save), common);
    assert_eq!(baseline_bytes(&fixture), baseline);
    set_background(&fixture, true);
    stop(&mut fixture);

    fs::write(&save, LOCAL_UPDATE).unwrap();
    let local = fingerprint_of(&save);
    {
        let conflicted = cold_scan_fixture(&fixture, "background-both-changed");
        let issues = finish_scan(&conflicted, &id);
        assert_eq!(issues[0]["id"], id, "{issues}");
        assert_eq!(issues[0]["kind"], "conflict", "{issues}");
        assert_eq!(fingerprint_of(&save), local);
        assert_eq!(fingerprint_of(&packages.join(&names[1])), cloud);
        assert_eq!(fs::read(&index).unwrap(), published);
        assert_eq!(cloud_packages(&packages), names);
        assert_eq!(baseline_bytes(&conflicted), baseline);
    }

    // 本机回到共同基线后，只有云端有更新；损坏的索引仍须挡住这次取回。
    fs::write(&save, COMMON).unwrap();
    let local = fingerprint_of(&save);
    let delta = broken_delta(&remote);
    {
        let blocked = cold_scan_fixture(&fixture, "background-pull-bad-index");
        assert_strict_index_refusal(&blocked, &id, &delta);
        assert_eq!(fingerprint_of(&save), local);
        assert_eq!(baseline_bytes(&blocked), baseline);
    }
    fs::remove_file(delta).unwrap();

    let recovered = cold_scan_fixture(&fixture, "background-pull-recovered");
    assert_eq!(finish_scan(&recovered, &id), json!([]));
    assert_eq!(fs::read(save).unwrap(), REMOTE_UPDATE);
    assert_published_baseline(&recovered, &remote, &id, &names[1]);
    assert_eq!(cloud_packages(&packages), names);
    assert_eq!(fingerprint_of(&packages.join(&names[1])), cloud);
    assert_eq!(fs::read(&index).unwrap(), published);
}
