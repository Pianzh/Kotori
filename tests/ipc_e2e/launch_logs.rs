use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::{wait_until, write_script};

#[test]
fn manual_and_automatic_daemon_starts_write_the_same_log_once() {
    let mut fixture = Fixture::new("daemon-log-modes");
    let config_dir = fixture.dir.join("custom-config");
    std::fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("custom.toml");
    std::fs::rename(&fixture.config, &config).unwrap();
    fixture.config = config;
    fixture.envs.push(("RUST_LOG".into(), "info".into()));
    let log_path = config_dir.join("logs/daemon.log");
    let startup = "Starting daemon mode";

    fixture.start();
    assert_eq!(fixture.logs().matches(startup).count(), 1);
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .unwrap()
            .matches(startup)
            .count(),
        1
    );
    let reply = fixture.rpc("daemon.log", json!({ "path": &fixture.config }));
    let daemon_log = reply["result"]["text"].as_str().unwrap();
    assert_eq!(daemon_log.matches(startup).count(), 1);
    assert!(!daemon_log.contains("[games.demo]"));
    fixture.rpc("daemon.shutdown", json!({}));
    assert!(fixture.wait_for_exit(Duration::from_secs(5)));

    let output = Command::new(env!("CARGO_BIN_EXE_kotori"))
        .args(["launch", "missing-game"])
        .env("KOTORI_CONFIG", &fixture.config)
        .env("KOTORI_SOCKET", &fixture.socket)
        .env("KOTORI_DATA_DIR", fixture.dir.join("data"))
        .env("RUST_LOG", "info")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("配置中找不到游戏"));
    fixture.rpc("daemon.shutdown", json!({}));
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&log_path)
            .is_ok_and(|log| log.matches("daemon stopped").count() >= 2)
    }));
    let log = std::fs::read_to_string(log_path).unwrap();
    assert_eq!(log.matches(startup).count(), 2, "{log}");
    assert_eq!(log.matches("daemon stopped").count(), 2, "{log}");
}

#[test]
fn launch_logs_capture_direct_and_gamescope_errors_and_refresh_while_running() {
    let mut fixture = Fixture::new("launch-logs");
    let game_dir = fixture.dir.join("launch-logs-game");
    std::fs::create_dir(&game_dir).unwrap();
    let exe = game_dir.join("launch-logs.exe");
    std::fs::write(&exe, "").unwrap();
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("/games/demo/game.exe", exe.to_str().unwrap());
    std::fs::write(&fixture.config, config).unwrap();

    write_script(
        &fixture.dir.join("bin/wine"),
        r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
if [ "$KOTORI_FAKE_SCOPE" = 1 ]; then
    printf 'wine running under gamescope\n' >&2
    exit 0
fi
if [ -f switch-to-early-exit ]; then
    printf 'wine stdout before failure\n'
    printf 'wine stderr before failure\n' >&2
    exit 19
fi
printf 'wine-started\n'
i=0
while [ ! -f finish-output ] && [ "$i" -lt 200 ]; do sleep 0.05; i=$((i + 1)); done
printf 'wine-latest-update\n' >&2
i=0
while [ ! -f finish-session ] && [ "$i" -lt 200 ]; do sleep 0.05; i=$((i + 1)); done
"#,
    );
    write_script(
        &fixture.dir.join("bin/gamescope"),
        r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
printf 'initial discarded diagnostic\n'
awk 'BEGIN { for (i = 0; i < 5000; i++) print "noisy gamescope diagnostics" }'
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
shift
KOTORI_FAKE_SCOPE=1 "$@"
printf 'gamescope final stdout error'
printf 'gamescope final stderr error\n' >&2
exit 23
"#,
    );
    fixture.start();

    let read_log = |fixture: &Fixture| -> Value {
        fixture.rpc("game.launch_log", json!({ "id": "demo" }))["result"].clone()
    };
    assert!(read_log(&fixture)["text"].is_null());
    let rejected = fixture.rpc(
        "game.launch_log",
        json!({ "id": "../../config.toml", "path": exe }),
    );
    assert!(rejected.get("error").is_some(), "{rejected}");

    let launched = fixture.rpc("game.launch", json!({ "id": "demo" }));
    assert!(launched.get("error").is_some(), "{launched}");
    assert!(wait_until(Duration::from_secs(3), || {
        let log = read_log(&fixture);
        log["text"].as_str().is_some_and(|text| {
            text.contains("gamescope final stdout error")
                && text.contains("gamescope final stderr error")
                && text.contains("wine running under gamescope")
                && !text.contains("initial discarded diagnostic")
                && text.contains("较早输出已省略")
                && text.contains("启动失败")
        })
    }));

    let changed = fixture.rpc(
        "game.update",
        json!({ "id": "demo", "direct_launch": true }),
    );
    assert!(changed.get("error").is_none(), "{changed}");
    let launched = fixture.rpc("game.launch", json!({ "id": "demo" }));
    assert!(launched.get("error").is_none(), "{launched}");
    let first = read_log(&fixture);
    let first = first["text"].as_str().unwrap();
    assert!(
        first.contains("wine-started") && !first.contains("wine-latest-update"),
        "{first}"
    );
    assert!(!first.contains("gamescope final"), "{first}");
    std::fs::write(game_dir.join("finish-output"), "").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        let log = read_log(&fixture);
        log["text"]
            .as_str()
            .is_some_and(|text| text.contains("wine-latest-update"))
    }));
    let status = fixture.rpc("daemon.status", json!({}));
    assert!(!status["result"]["sessions"].as_array().unwrap().is_empty());
    std::fs::write(game_dir.join("finish-session"), "").unwrap();
    std::fs::write(game_dir.join("switch-to-early-exit"), "").unwrap();
    let launched = fixture.rpc("game.launch", json!({ "id": "demo" }));
    assert!(launched.get("error").is_some(), "{launched}");

    assert!(wait_until(Duration::from_secs(3), || {
        let daemon_log = fixture.logs();
        daemon_log.contains("wine stdout before failure")
            && daemon_log.contains("wine stderr before failure")
    }));

    fixture.rpc("daemon.shutdown", json!({}));
    assert!(fixture.wait_for_exit(Duration::from_secs(3)));
    fixture.start();
    let log = read_log(&fixture);
    let text = log["text"].as_str().unwrap();
    assert!(
        text.contains("启动失败")
            && text.contains("wine stdout before failure")
            && text.contains("wine stderr before failure"),
        "{text}"
    );
    assert!(!text.contains("wine-started"), "{text}");
}
