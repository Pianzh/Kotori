use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::{cloud_packages, rclone_calls, wait_until, write_script};
use crate::sync_background::finish_scan;
use crate::sync_launch::{baseline_bytes, make_game_with_exe, spawn_watched};

fn exe_name(tag: &str) -> String {
    format!("{tag}-game.exe")
}

fn setup(tag: &str) -> (Fixture, String, PathBuf, PathBuf) {
    let mut fixture = Fixture::new(tag);
    let remote = fixture.enable_fake_sync(true);
    fixture.enable_fake_display();
    fixture.start();
    let disabled = fixture.rpc("game.update", json!({"id":"demo", "sync_enabled":false}));
    assert_eq!(disabled["result"]["success"], true, "{disabled}");
    let (id, saves, _) = make_game_with_exe(
        &fixture,
        "Empty Restore",
        &exe_name(tag),
        b"\x7fELF empty restore fixture",
    );
    (fixture, id, saves, remote)
}

fn sync_now(fixture: &Fixture, id: &str) -> Value {
    fixture.rpc("sync.now", json!({"id":id}))["result"].clone()
}

fn publish(fixture: &Fixture, id: &str) {
    let outcome = sync_now(fixture, id);
    assert_eq!(outcome["ok"], true, "{outcome}");
    assert_eq!(
        outcome["games"][0]["locations"][0]["action"], "uploaded",
        "{outcome}"
    );
}

fn stale_baseline(fixture: &Fixture) {
    let path = fs::read_dir(fixture.dir.join("data/sync-baseline"))
        .unwrap()
        .find_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|ext| ext == "json")).then_some(path)
        })
        .unwrap();
    let mut baseline: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    baseline["stamp"] = json!("20200101T000000Z");
    baseline["digest"] = json!("0".repeat(64));
    fs::write(path, serde_json::to_vec(&baseline).unwrap()).unwrap();
}

#[test]
fn switching_wine_environments_leaves_saves_alone_until_normal_sync() {
    let (fixture, id, _, remote) = setup("empty-wine-switch");
    let register = |name: &str| {
        let prefix = fixture.dir.join(name);
        let saves = prefix.join("drive_c/users/player/AppData/Roaming/Game");
        fs::create_dir_all(&saves).unwrap();
        let added = fixture.rpc("wine.runtime_set", json!({
            "action":"save", "name":name, "kind":"wine", "path":fixture.dir.join("bin/wine"), "prefix":prefix
        }));
        let entries = added["result"]["runtimes"].as_array().unwrap();
        let runtime = entries.iter().find(|entry| entry["name"] == name).unwrap();
        (runtime["id"].clone(), saves.join("slot.dat"))
    };
    let (a, original) = register("prefix-a");
    let (b, second) = register("prefix-b");
    let select = |runtime| {
        let response = fixture.rpc(
            "game.update",
            json!({"id":id,"wine_runtime":runtime,
            "save_paths":[{"kind":"windows", "path":"%APPDATA%\\Game"}]}),
        );
        assert_eq!(response["result"]["success"], true, "{response}");
    };
    select(a);
    fs::write(&original, b"saved in A").unwrap();
    publish(&fixture, &id);
    let calls = rclone_calls(&fixture);
    select(b);
    assert_eq!(rclone_calls(&fixture), calls);
    assert!(!second.exists());
    let preview = fixture.rpc("sync.snapshot", json!({"id":id}));
    assert_eq!(preview["result"]["local"]["empty"], true, "{preview}");
    assert_eq!(preview["result"]["decision"], "pull", "{preview}");
    let result = sync_now(&fixture, &id);
    assert_eq!(
        result["games"][0]["locations"][0]["action"], "pulled",
        "{result}"
    );
    assert_eq!(fs::read(second).unwrap(), fs::read(original).unwrap());
    assert_eq!(cloud_packages(&remote.join("games").join(id)).len(), 1);
}

fn wait_for_blocked_exit(fixture: &Fixture, id: &str) {
    assert!(
        wait_until(Duration::from_secs(10), || {
            let status = fixture.rpc("sync.game_status", json!({"id":id}));
            status["result"]["last"]["action"] == "上传"
                && status["result"]["auto_upload_blocked"]["reason"] == "launch_sync_not_done"
        }),
        "{}",
        fixture.logs()
    );
}

#[test]
fn manual_sync_skips_a_cloudless_empty_folder_and_recovers_a_bound_backup() {
    let (fixture, id, saves, remote) = setup("empty-manual");
    let packages = remote.join("games").join(&id);
    let before = rclone_calls(&fixture).len();
    let skipped = sync_now(&fixture, &id);
    assert_eq!(skipped["ok"], true, "{skipped}");
    assert_eq!(
        skipped["games"][0]["locations"][0]["action"], "skipped",
        "{skipped}"
    );
    assert_eq!(rclone_calls(&fixture).len(), before);
    assert!(cloud_packages(&packages).is_empty());

    let save = saves.join("save.dat");
    fs::write(&save, []).unwrap();
    publish(&fixture, &id);
    let published = cloud_packages(&packages);
    fs::remove_dir_all(saves).unwrap();
    stale_baseline(&fixture);
    let recovered = sync_now(&fixture, &id);
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(
        recovered["games"][0]["locations"][0]["action"], "pulled",
        "{recovered}"
    );
    assert_eq!(fs::read(save).unwrap(), b"");
    assert_eq!(cloud_packages(&packages), published);
    let baseline: Value = serde_json::from_slice(&baseline_bytes(&fixture)).unwrap();
    assert_eq!(baseline["stamp"], published[0].trim_end_matches(".zip"));
}

#[test]
fn background_scan_recovers_empty_saves_without_using_the_stale_baseline() {
    let (fixture, id, saves, remote) = setup("empty-background");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    fs::remove_file(&save).unwrap();
    stale_baseline(&fixture);
    assert_eq!(finish_scan(&fixture, &id), json!([]));
    assert_eq!(fs::read(save).unwrap(), b"cloud backup");
    assert_eq!(cloud_packages(&packages), published);
    let baseline: Value = serde_json::from_slice(&baseline_bytes(&fixture)).unwrap();
    assert_eq!(baseline["stamp"], published[0].trim_end_matches(".zip"));
}

#[test]
fn launch_recovers_empty_local_saves_before_the_game_can_read_them() {
    let (fixture, id, saves, remote) = setup("empty-launch");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    fs::remove_file(&save).unwrap();
    stale_baseline(&fixture);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    write_script(
        &fixture.dir.join("bin/gamescope"),
        "#!/bin/sh\nexec /bin/sleep 2\n",
    );
    let launched = fixture.rpc("game.launch", json!({"id":id,"selfcheck":true}));
    assert_eq!(
        launched["result"]["sync_pull"]["decision"], "pull",
        "{launched}"
    );
    assert_eq!(
        launched["result"]["sync_pull"]["settled"], true,
        "{launched}"
    );
    assert_eq!(fs::read(save).unwrap(), b"cloud backup");
    assert_eq!(cloud_packages(&packages), published);
    let baseline: Value = serde_json::from_slice(&baseline_bytes(&fixture)).unwrap();
    assert_eq!(baseline["stamp"], published[0].trim_end_matches(".zip"));
}

#[test]
fn a_failed_empty_launch_restore_blocks_exit_upload_even_after_the_game_writes_a_save() {
    let (fixture, id, saves, remote) = setup("empty-launch-fail");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    fs::remove_file(&save).unwrap();
    let baseline = baseline_bytes(&fixture);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    fs::write(packages.join(&published[0]), b"corrupt ZIP").unwrap();
    write_script(
        &fixture.dir.join("bin/gamescope"),
        "#!/bin/sh\nexec /bin/sleep 2\n",
    );
    let launched = fixture.rpc("game.launch", json!({"id":id,"selfcheck":true}));
    assert!(launched["result"]["session_id"].is_string(), "{launched}");
    assert_eq!(
        launched["result"]["sync_pull"]["decision"], "pull",
        "{launched}"
    );
    assert_eq!(
        launched["result"]["sync_pull"]["settled"], false,
        "{launched}"
    );
    assert!(!save.exists());
    fs::write(&save, b"new local save").unwrap();
    let stale_choice = fixture.rpc("sync.allow_upload", json!({"id":id}));
    assert_eq!(stale_choice["result"]["settled"], false, "{stale_choice}");
    wait_for_blocked_exit(&fixture, &id);
    assert_eq!(fs::read(save).unwrap(), b"new local save");
    assert_eq!(baseline_bytes(&fixture), baseline);
    assert_eq!(cloud_packages(&packages), published);
}

#[test]
fn unknown_cloud_blocks_the_first_exit_upload_even_after_the_index_recovers() {
    let (fixture, id, saves, remote) = setup("empty-cloud-unknown");
    let index = remote.join("index/kotori-index.json");
    fs::create_dir_all(index.parent().unwrap()).unwrap();
    fs::write(&index, b"unreadable index").unwrap();
    let unknown = fixture.rpc("sync.cloud_list", json!({"refresh":true}));
    assert!(
        unknown["error"].is_object() || !unknown["result"]["refresh_error"].is_null(),
        "{unknown}"
    );
    write_script(
        &fixture.dir.join("bin/gamescope"),
        "#!/bin/sh\nexec /bin/sleep 4\n",
    );
    let launched = fixture.rpc("game.launch", json!({"id":id}));
    assert!(launched["result"]["session_id"].is_string(), "{launched}");
    assert_eq!(
        launched["result"]["sync_pull"]["decision"], "no_sync",
        "{launched}"
    );
    assert_eq!(
        launched["result"]["sync_pull"]["settled"], false,
        "{launched}"
    );

    let save = saves.join("save.dat");
    fs::write(&save, b"first local progress").unwrap();
    fs::remove_file(index).unwrap();
    let refreshed = fixture.rpc("sync.cloud_list", json!({"refresh":true}));
    assert_eq!(refreshed["result"]["indexed"], false, "{refreshed}");
    let stale_choice = fixture.rpc("sync.allow_upload", json!({"id":id}));
    assert_eq!(stale_choice["result"]["settled"], false, "{stale_choice}");
    wait_for_blocked_exit(&fixture, &id);
    assert_eq!(fs::read(save).unwrap(), b"first local progress");
    assert!(cloud_packages(&remote.join("games").join(&id)).is_empty());
    assert!(
        !fs::read_to_string(&fixture.config)
            .unwrap()
            .contains("cloud_id")
    );
}

#[test]
fn observed_external_game_does_not_restore_or_authorize_upload_with_empty_local_saves() {
    let (fixture, id, saves, remote) = setup("empty-observed");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    let baseline = baseline_bytes(&fixture);
    fs::remove_file(&save).unwrap();
    let before = rclone_calls(&fixture).len();
    let mut child = spawn_watched(
        &fixture,
        &id,
        &saves.parent().unwrap().join(exe_name("empty-observed")),
    );

    let manual = sync_now(&fixture, &id);
    assert_eq!(manual["ok"], false, "{manual}");
    assert!(
        manual["games"][0]["error"]
            .as_str()
            .unwrap()
            .contains("游戏正在运行"),
        "{manual}"
    );
    assert!(!save.exists());
    let stale_choice = fixture.rpc("sync.allow_upload", json!({"id":id}));
    assert_eq!(stale_choice["result"]["settled"], false, "{stale_choice}");
    fs::write(&save, b"played while observed").unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for_blocked_exit(&fixture, &id);
    assert_eq!(fs::read(save).unwrap(), b"played while observed");
    assert_eq!(baseline_bytes(&fixture), baseline);
    assert_eq!(cloud_packages(&packages), published);
    assert!(
        rclone_calls(&fixture)[before..]
            .iter()
            .all(|call| !call.contains(".zip"))
    );
}

#[test]
fn an_external_process_with_tracking_disabled_still_blocks_manual_restore() {
    let (fixture, id, saves, remote) = setup("empty-untracked");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    fs::remove_file(&save).unwrap();
    let disabled = fixture.rpc("game.update", json!({"id":id,"auto_watch":false}));
    assert_eq!(disabled["result"]["success"], true, "{disabled}");
    let exe = saves.parent().unwrap().join(exe_name("empty-untracked"));
    fs::copy("/bin/sleep", &exe).unwrap();
    let before = rclone_calls(&fixture).len();
    let mut child = std::process::Command::new(&exe).arg("30").spawn().unwrap();
    let manual = sync_now(&fixture, &id);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(manual["ok"], false, "{manual}");
    assert!(
        manual["games"][0]["error"]
            .as_str()
            .unwrap()
            .contains("游戏正在运行"),
        "{manual}"
    );
    assert!(!save.exists());
    assert_eq!(cloud_packages(&remote.join("games").join(&id)).len(), 1);
    assert!(
        rclone_calls(&fixture)[before..]
            .iter()
            .all(|call| !call.contains(".zip"))
    );
}

#[test]
fn a_daemon_launched_session_also_blocks_manual_restore() {
    let (fixture, id, saves, remote) = setup("empty-active-launch");
    let save = saves.join("save.dat");
    fs::write(&save, b"cloud backup").unwrap();
    publish(&fixture, &id);
    write_script(
        &fixture.dir.join("bin/gamescope"),
        "#!/bin/sh\nexec /bin/sleep 8\n",
    );
    let launched = fixture.rpc("game.launch", json!({"id":id,"selfcheck":true}));
    assert!(launched["result"]["session_id"].is_string(), "{launched}");
    fs::remove_file(&save).unwrap();
    let before = rclone_calls(&fixture).len();
    let manual = sync_now(&fixture, &id);
    assert_eq!(manual["ok"], false, "{manual}");
    assert!(
        manual["games"][0]["error"]
            .as_str()
            .unwrap()
            .contains("游戏正在运行"),
        "{manual}"
    );
    assert!(!save.exists());
    assert_eq!(cloud_packages(&remote.join("games").join(&id)).len(), 1);
    assert!(
        rclone_calls(&fixture)[before..]
            .iter()
            .all(|call| !call.contains(".zip"))
    );
}

#[test]
fn an_empty_whitelist_restores_only_its_registered_files() {
    let (fixture, id, saves, remote) = setup("empty-root-whitelist");
    let root = saves.parent().unwrap();
    let saved_paths = json!([{"kind":"root_whitelist", "path":".", "rules":[
        {"kind":"file", "path":"progress.dat"}, {"kind":"folder", "path":"slots"}
    ]}]);
    let updated = fixture.rpc("game.update", json!({"id":id,"save_paths":saved_paths}));
    assert_eq!(updated["result"]["success"], true, "{updated}");
    let save = root.join("progress.dat");
    let empty_required = root.join("slots");
    let unrelated = root.join("not-a-save.dat");
    fs::write(&save, b"cloud progress").unwrap();
    fs::create_dir(&empty_required).unwrap();
    fs::write(&unrelated, b"old unrelated data").unwrap();
    publish(&fixture, &id);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    fs::write(&unrelated, b"unrelated local data").unwrap();
    fs::remove_file(&save).unwrap();
    fs::remove_dir(&empty_required).unwrap();
    stale_baseline(&fixture);
    assert_eq!(finish_scan(&fixture, &id), json!([]));
    assert_eq!(fs::read(save).unwrap(), b"cloud progress");
    assert!(empty_required.is_dir());
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated local data");
    assert_eq!(cloud_packages(&packages), published);
}

#[test]
fn partial_saves_are_not_empty_but_a_readable_layout_with_zero_files_is_restored() {
    let (fixture, id, saves, remote) = setup("partial-empty-layout");
    let second = saves.parent().unwrap().join("other");
    fs::create_dir(&second).unwrap();
    let updated = fixture.rpc(
        "game.update",
        json!({"id":id,"save_paths":["savedata","other"]}),
    );
    assert_eq!(updated["result"]["success"], true, "{updated}");
    fs::write(saves.join("save.dat"), b"cloud progress").unwrap();
    fs::write(second.join("other.dat"), b"second location").unwrap();
    publish(&fixture, &id);
    let packages = remote.join("games").join(&id);
    let published = cloud_packages(&packages);
    // 文件内容为空，仍然算本地已有进度，不能按全空取回。
    fs::write(saves.join("save.dat"), []).unwrap();
    fs::remove_dir_all(&second).unwrap();
    let before = rclone_calls(&fixture).len();
    let refused = sync_now(&fixture, &id);
    assert_eq!(refused["ok"], false, "{refused}");
    let issues = finish_scan(&fixture, &id);
    assert_eq!(issues[0]["id"], id, "{issues}");
    assert_eq!(issues[0]["kind"], "uncertain", "{issues}");
    assert_eq!(fs::read(saves.join("save.dat")).unwrap(), b"");
    assert!(!second.exists());
    assert_eq!(cloud_packages(&packages), published);
    assert!(
        rclone_calls(&fixture)[before..]
            .iter()
            .all(|call| !call.contains(".zip"))
    );

    // 同一个位置保留空目录，另一位置从可读的游戏目录确认未创建。
    fs::remove_file(saves.join("save.dat")).unwrap();
    let restored = sync_now(&fixture, &id);
    assert_eq!(restored["ok"], true, "{restored}");
    assert_eq!(fs::read(saves.join("save.dat")).unwrap(), b"cloud progress");
    assert_eq!(
        fs::read(second.join("other.dat")).unwrap(),
        b"second location"
    );
    assert_eq!(cloud_packages(&packages), published);
}
