use serde_json::{Value, json};

use super::fixture::Fixture;
use super::helpers::write_script;

#[test]
fn launch_environment_changes_reach_gamescope_and_direct_wine_without_restarting() {
    let mut fixture = Fixture::new("launch-environment");
    let exe = fixture.dir.join("env-probe.exe");
    std::fs::write(&exe, b"").unwrap();
    let probe = fixture.dir.join("env-result");
    fixture.envs.extend([
        ("TEST_INHERITED".into(), "original".into()),
        ("TEST_EMPTY".into(), "original".into()),
        ("TEST_REPORT".into(), probe.display().to_string()),
    ]);
    for engine in ["wine", "gamescope"] {
        write_script(
            &fixture.dir.join("bin").join(engine),
            r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
printf '%s|%s|%s' "${0##*/}" "${TEST_INHERITED-missing}" "${TEST_EMPTY-missing}" > "$TEST_REPORT"
exit 33
"#,
        );
    }
    fixture.start();
    let game = fixture.rpc("game.create", json!({"name":"Env Probe", "exe_path":exe}));
    let id = game["result"]["id"].as_str().unwrap();
    for patch in [
        json!({"name":"TEST_INHERITED", "mode":"unset", "value":""}),
        json!({"name":"TEST_EMPTY", "mode":"set", "value":""}),
    ] {
        assert!(
            fixture
                .rpc("launch.graphics_set", patch)
                .get("error")
                .is_none()
        );
    }
    fixture.rpc("game.launch", json!({"id":id}));
    assert_eq!(
        std::fs::read_to_string(&probe).unwrap(),
        "gamescope|missing|"
    );
    fixture.rpc("game.update", json!({"id":id, "direct_launch":true}));
    let text = fixture.rpc("launch.graphics_text", json!({}));
    let baseline = text["result"]["overrides"].as_str().unwrap();
    let inherited = text["result"]["environment"].as_str().unwrap();
    assert!(
        inherited
            .lines()
            .any(|line| line == "TEST_INHERITED=original")
    );
    let saved = fixture.rpc(
        "launch.graphics_text_set",
        json!({"baseline":baseline,"draft":"TEST_EMPTY="}),
    );
    assert!(saved.get("error").is_none(), "{:?}", saved.get("error"));
    fixture.rpc("game.launch", json!({"id":id}));
    assert_eq!(std::fs::read_to_string(&probe).unwrap(), "wine|original|");
}

#[test]
fn gamescope_path_updates_the_next_launch_and_environment_check() {
    let mut fixture = Fixture::new("gamescope-path");
    let auto_probe = fixture.enable_fake_display();
    let exe = fixture.dir.join("kotori-gamescope-path-fixture.exe");
    std::fs::write(&exe, b"").unwrap();
    let prefix = fixture.dir.join("prefix");
    std::fs::create_dir_all(prefix.join("drive_c")).unwrap();
    write_script(&fixture.dir.join("bin/wine"), "#!/bin/sh\necho wine-test\n");
    write_script(&fixture.dir.join("bin/wineserver"), "#!/bin/sh\nexit 0\n");
    let custom = fixture.dir.join("gamescope custom");
    write_script(
        &custom,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gamescope version 3.16.42'; exit 0; fi\nexec sleep 8\n",
    );
    let next = fixture.dir.join("alternate gamescope");
    write_script(&next, "#!/bin/sh\nexit 42\n");
    fixture.start();

    // The fixture starts with an old config, without [launch].
    let status = fixture.rpc("gamescope.status", Value::Null);
    assert_eq!(status["result"], json!({ "path": null }), "{status}");
    let created = fixture.rpc(
        "game.create",
        json!({ "name": "Launch Test", "exe_path": exe }),
    );
    let game = &created["result"]["id"];
    assert_eq!(game, "launch-test", "{created}");
    let updated = fixture.rpc("game.update", json!({ "id": game, "wine_prefix": prefix }));
    assert_eq!(updated["result"]["success"], true, "{updated}");

    let invalid = fixture.rpc("gamescope.set_path", json!({ "path": "relative" }));
    assert!(invalid["error"]["message"].is_string(), "{invalid}");
    let saved = fixture.rpc("gamescope.set_path", json!({ "path": custom }));
    assert_eq!(saved["result"]["path"], json!(custom), "{saved}");
    let config_body = std::fs::read_to_string(&fixture.config).unwrap();
    assert!(config_body.contains("gamescope_path = "), "{config_body}");

    let report = fixture.rpc("env.report", Value::Null);
    let gamescope = report["result"]["checks"]
        .as_array()
        .unwrap_or_else(|| panic!("{report}"))
        .iter()
        .find(|check| check["id"] == "gamescope")
        .unwrap();
    let detail = gamescope["detail"].as_str().unwrap();
    assert!(
        detail.contains("3.16.42") && detail.contains(custom.to_str().unwrap()),
        "{report}"
    );

    let launched = fixture.rpc("game.launch", json!({ "id": game }));
    let session = launched["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{launched}"));
    assert!(!auto_probe.exists());
    let saved = fixture.rpc("gamescope.set_path", json!({ "path": next }));
    assert_eq!(saved["result"]["path"], json!(next), "{saved}");
    let status = fixture.rpc("daemon.status", Value::Null);
    assert_eq!(
        status["result"]["sessions"][0]["session_id"], session,
        "{status}"
    );
    let stopped = fixture.rpc("game.stop", json!({ "session_id": session }));
    assert_eq!(stopped["result"]["success"], true, "{stopped}");

    let launched = fixture.rpc("game.launch", json!({ "id": game }));
    let message = launched["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(next.to_str().unwrap()) && message.contains("42"),
        "{launched}"
    );
    assert!(!auto_probe.exists());

    let cleared = fixture.rpc("gamescope.set_path", json!({ "path": null }));
    assert_eq!(cleared["result"], json!({ "path": null }), "{cleared}");
    assert!(
        !std::fs::read_to_string(&fixture.config)
            .unwrap()
            .contains("gamescope_path")
    );
    let launched = fixture.rpc("game.launch", json!({ "id": game }));
    assert!(auto_probe.exists(), "{launched}");
}
