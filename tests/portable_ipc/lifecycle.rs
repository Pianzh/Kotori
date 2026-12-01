//! 从真实进程生命周期一直验证到云端字节；ready/release 握手避免固定 sleep 窗口。

use std::io::Read;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::fixture::{ChildGuard, Fixture, wait_until};

fn has_session(fixture: &Fixture) -> bool {
    fixture.rpc("daemon.status", json!({}))["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["game_id"] == "journey")
}

fn journey(observe: bool) {
    let mut fixture = Fixture::new(if observe { "observe" } else { "direct" });
    fixture.start();
    let exe = fixture.game_exe();
    let ready = fixture.dir.join("ready");
    let release = fixture.dir.join("release");
    let saves = fixture.dir.join("savedata");
    std::fs::create_dir_all(&saves).unwrap();
    let response = fixture.rpc("game.create", json!({"name":"Journey", "exe_path":exe}));
    assert_eq!(response["result"]["id"], "journey", "{response}");
    let args = json!(["--game", ready, release]);
    let response = fixture.rpc("game.update", json!({"id":"journey", "direct_launch":true, "auto_watch":observe, "launch_args":args, "save_paths":["savedata"]}));
    assert_eq!(response["result"]["success"], true, "{response}");
    let response = fixture.rpc(
        "sync.set_credentials",
        json!({"key_id":"fixture-id", "app_key":"fixture-key"}),
    );
    assert_eq!(response["result"]["stored"], true, "{response}");

    let mut game = if observe {
        Some(ChildGuard(
            Command::new(&exe)
                .arg("--game")
                .arg(&ready)
                .arg(&release)
                .spawn()
                .unwrap(),
        ))
    } else {
        let response = fixture.rpc("game.launch", json!({"id":"journey"}));
        assert!(response["result"]["session_id"].is_string(), "{response}");
        None
    };
    assert!(
        wait_until(Duration::from_secs(15), || ready.is_file()),
        "game did not signal ready"
    );
    assert!(
        wait_until(Duration::from_secs(30), || has_session(&fixture)),
        "session never appeared\n{}",
        fixture.logs()
    );
    // 只有确认进程和会话都活着，才模拟本次游戏写入并释放进程。
    let payload = b"new progress\0\xff\n";
    std::fs::write(saves.join("progress.dat"), payload).unwrap();
    std::fs::write(&release, b"exit").unwrap();
    if let Some(child) = game.as_mut() {
        assert!(wait_until(Duration::from_secs(10), || child
            .0
            .try_wait()
            .unwrap()
            .is_some()));
        assert!(child.0.wait().unwrap().success());
    }
    assert!(
        wait_until(Duration::from_secs(30), || !has_session(&fixture)),
        "session outlived game"
    );
    let remote = fixture.dir.join("bucket/fixture/saves");
    let packages = remote.join("games/journey");
    let index_path = remote.join("index/kotori-index.json");
    let mut published = None;
    // 包先上传，索引后发布。等待索引指向实际包的过程只读桶，不发 RPC。
    assert!(
        wait_until(Duration::from_secs(30), || {
            let index = std::fs::read(&index_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let Some(game) = index.as_ref().and_then(|index| {
                index["games"]
                    .as_array()?
                    .iter()
                    .find(|game| game["cloud_key"] == "journey")
            }) else {
                return false;
            };
            let (Some(stamp), Some(digest)) =
                (game["latest"].as_str(), game["latest_digest"].as_str())
            else {
                return false;
            };
            let package = packages.join(format!("{stamp}.zip"));
            if !package.is_file() {
                return false;
            }
            assert_eq!(game["versions"], 1, "{game}");
            published = Some((package, digest.to_owned()));
            true
        }),
        "exit upload did not publish an index entry and its package\n{}",
        fixture.logs()
    );
    let (package, digest) = published.unwrap();
    // 独立读取 ZIP，防止上传与恢复两端共享错误却互相抵消。
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&package).unwrap()).unwrap();
    let manifest: Value =
        serde_json::from_reader(archive.by_name("kotori-manifest.json").unwrap()).unwrap();
    assert_eq!(
        manifest["digest"], digest,
        "index digest must identify the published package"
    );
    let mut found = 0;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).unwrap();
        if file.name().ends_with("/progress.dat") {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, payload);
            found += 1;
        }
    }
    assert_eq!(found, 1, "uploaded archive lacks game progress");
    drop(archive);

    // 索引发布后 daemon 才记账；每秒最多一次请求，直到目标游戏记录最终上传结果。
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = fixture.rpc("sync.status", json!({}));
        let games = response["result"]["games"]
            .as_array()
            .expect("sync.status must return games");
        if let Some(game) = games.iter().find(|game| game["id"] == "journey")
            && game["last"]["action"] == "上传"
        {
            assert_eq!(game["last"]["ok"], true, "{response}\n{}", fixture.logs());
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "sync.status 没记下这次上传: {response}\n{}",
            fixture.logs()
        );
        std::thread::sleep(Duration::from_secs(1).min(remaining));
    }
    let files: Vec<_> = std::fs::read_dir(&packages)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "zip"))
        .collect();
    assert_eq!(files, [package], "one exit should publish one package");
    fixture.shutdown();
}

#[test]
fn direct_exit_uploads_the_actual_save_bytes() {
    journey(false);
}

#[test]
fn externally_started_game_uploads_after_exit() {
    journey(true);
}
