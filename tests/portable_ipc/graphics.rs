//! 启动环境的继承、掩码与逐项持久化，通过真实 daemon 端点验证。

use serde_json::{Value, json};

use crate::fixture::Fixture;

const SECRET: &str = "KOTORI_TEST_GRAPHICS_TOKEN";
const OTHER_SECRET: &str = "KOTORI_TEST_GRAPHICS_OTHER_TOKEN";
const INHERITED: &str = "fixture-graphics-inherited";
const OVERRIDE: &str = "fixture-graphics-override";
const OTHER_INHERITED: &str = "fixture-graphics-other-inherited";
const NEW_VARIABLE: &str = "KOTORI_TEST_GRAPHICS_NEW";

fn result(fixture: &Fixture, method: &str, params: Value) -> Value {
    let response = fixture.rpc(method, params);
    assert!(response.get("error").is_none(), "{response}");
    response["result"].clone()
}

fn graphics(fixture: &Fixture, params: Value) -> Value {
    result(fixture, "launch.graphics", params)
}

fn set(fixture: &Fixture, name: &str, mode: &str, value: &str) -> Value {
    result(
        fixture,
        "launch.graphics_set",
        json!({ "name": name, "mode": mode, "value": value }),
    )
}

fn variable<'a>(state: &'a Value, name: &str) -> Option<&'a Value> {
    state["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
}

fn row<'a>(state: &'a Value, name: &str) -> &'a Value {
    variable(state, name).unwrap_or_else(|| panic!("missing variable {name}"))
}

#[test]
fn graphics_redacts_by_default_and_reveals_only_one_variable() {
    let mut fixture = Fixture::new("graphics-redaction");
    let diagnostics = [
        ("VK_ICD_FILENAMES", "/example/icd.json"),
        ("VK_DRIVER_FILES", "/example/vulkan.json"),
        ("__EGL_VENDOR_LIBRARY_FILENAMES", "/example/egl.json"),
        ("XDG_RUNTIME_DIR", "/example/runtime"),
    ];
    fixture
        .daemon_env
        .extend(diagnostics.map(|(name, value)| (name, value.into())));
    fixture.daemon_env.extend([
        (SECRET, INHERITED.into()),
        (OTHER_SECRET, OTHER_INHERITED.into()),
        ("DISPLAY", ":440".into()),
        ("RUST_LOG", "debug".into()),
    ]);
    fixture.start();

    let state = graphics(&fixture, json!({}));
    assert!(state["devices"].is_array());
    assert_eq!(state["gpu"], "");
    assert_eq!(row(&state, "DISPLAY")["effective"], ":440");
    for (name, value) in diagnostics {
        let row = row(&state, name);
        assert_eq!(row["sensitive"], false);
        assert_eq!(row["inherited"], value);
        assert_eq!(row["effective"], value);
    }
    assert_eq!(row(&state, SECRET)["sensitive"], true);
    assert_eq!(row(&state, SECRET)["mode"], "inherit");
    assert_eq!(row(&state, SECRET)["inherited_present"], true);
    assert!(row(&state, SECRET)["inherited"].is_null());
    assert!(row(&state, OTHER_SECRET)["effective"].is_null());

    let updated = set(&fixture, SECRET, "set", OVERRIDE);
    assert_eq!(row(&updated, SECRET)["mode"], "set");
    assert_eq!(row(&updated, SECRET)["effective_present"], true);
    assert!(row(&updated, SECRET)["effective"].is_null());
    assert!(!updated.to_string().contains(OVERRIDE));

    let revealed = graphics(&fixture, json!({ "reveal": SECRET }));
    assert_eq!(row(&revealed, SECRET)["inherited"], INHERITED);
    assert_eq!(row(&revealed, SECRET)["effective"], OVERRIDE);
    assert!(row(&revealed, OTHER_SECRET)["inherited"].is_null());
    assert!(row(&revealed, OTHER_SECRET)["effective"].is_null());
    assert!(row(&graphics(&fixture, json!({})), SECRET)["effective"].is_null());

    let malformed = fixture.rpc(
        "launch.graphics_set",
        json!({
            "name": SECRET, "mode": "set", "value": OVERRIDE, "gpu": ""
        }),
    );
    assert_eq!(malformed["error"]["code"], -32602);
    assert!(!malformed.to_string().contains(OVERRIDE));
    let malformed_reveal = fixture.rpc("launch.graphics", json!({ (OVERRIDE): SECRET }));
    assert_eq!(malformed_reveal["error"]["code"], -32602);
    let invalid_value = fixture.rpc(
        "launch.graphics_set",
        json!({ "name": SECRET, "mode": "set", "value": format!("{OVERRIDE}\0") }),
    );
    assert_eq!(invalid_value["error"]["code"], -32602);
    assert!(!invalid_value.to_string().contains(OVERRIDE));
    let invalid_gpu = fixture.rpc("launch.graphics_set", json!({ "gpu": OVERRIDE }));
    assert!(invalid_gpu.get("error").is_some());
    assert!(!invalid_gpu.to_string().contains(OVERRIDE));
    assert_eq!(graphics(&fixture, json!({}))["gpu"], "");

    fixture.shutdown();
    let log = fixture.logs();
    assert!(log.contains("launch.graphics_set"));
    for value in [INHERITED, OVERRIDE, OTHER_INHERITED] {
        assert!(!log.contains(value));
    }
}

#[test]
fn graphics_merges_concurrent_edits_and_preserves_the_daemon_baseline() {
    use std::io::Write;

    let mut fixture = Fixture::new("graphics-merge");
    fixture.daemon_env.push((SECRET, INHERITED.into()));
    // 模拟配置里保留了另一台机器的显卡选择，无须测试机实际装 GPU。
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(fixture.dir.join("config.toml"))
            .unwrap(),
        "\n[launch]\ngpu = 'pci:ffff:ff:1f.0'"
    )
    .unwrap();
    fixture.start();
    let state = set(&fixture, SECRET, "set", OVERRIDE);
    assert_eq!(state["gpu"], "pci:ffff:ff:1f.0");

    std::thread::scope(|scope| {
        scope.spawn(|| set(&fixture, SECRET, "unset", ""));
        scope.spawn(|| set(&fixture, NEW_VARIABLE, "set", ""));
        scope.spawn(|| result(&fixture, "launch.graphics_set", json!({ "gpu": "" })));
    });

    fixture.shutdown();
    fixture.start();
    let state = graphics(&fixture, json!({ "reveal": SECRET }));
    assert_eq!(state["gpu"], "");
    let unset = row(&state, SECRET);
    assert_eq!(unset["mode"], "unset");
    assert_eq!(unset["inherited"], INHERITED);
    assert_eq!(unset["effective_present"], false);
    assert!(unset["effective"].is_null());

    let state = graphics(&fixture, json!({ "reveal": NEW_VARIABLE }));
    let empty = row(&state, NEW_VARIABLE);
    assert_eq!(empty["mode"], "set");
    assert_eq!(empty["inherited_present"], false);
    assert_eq!(empty["effective"], "");

    set(&fixture, SECRET, "inherit", "");
    let state = set(&fixture, NEW_VARIABLE, "inherit", "");
    assert!(variable(&state, NEW_VARIABLE).is_none());
    let state = graphics(&fixture, json!({ "reveal": SECRET }));
    assert_eq!(row(&state, SECRET)["mode"], "inherit");
    assert_eq!(row(&state, SECRET)["effective"], INHERITED);
    fixture.shutdown();
}

#[cfg(unix)]
#[test]
fn graphics_keeps_representable_keys_with_non_utf8_inherited_values() {
    use std::os::unix::ffi::OsStringExt;

    let mut fixture = Fixture::new("graphics-non-utf8");
    fixture
        .daemon_env
        .push((SECRET, std::ffi::OsString::from_vec(vec![0xff])));
    fixture.start();

    let state = graphics(&fixture, json!({ "reveal": SECRET }));
    let present = row(&state, SECRET);
    assert_eq!(present["inherited_present"], true);
    assert_eq!(present["effective_present"], true);
    assert!(present["inherited"].is_null());
    assert!(present["effective"].is_null());
    let text = result(&fixture, "launch.graphics_text", json!({}));
    let escaped = format!("{SECRET}=b\"ff\"");
    assert!(has_line(&text, "environment", &escaped));
    assert!(has_line(&text, "effective", &escaped));
    assert_eq!(row(&state, "WINEPREFIX")["owner"], "wine_prefix");
    assert_eq!(row(&state, "ENABLE_GAMESCOPE_WSI")["owner"], "gamescope");
    let wine = fixture.rpc(
        "launch.graphics_set",
        json!({ "name": "WINEPREFIX", "mode": "set", "value": "/another/prefix" }),
    );
    assert!(wine.get("error").is_some());
    assert!(row(&graphics(&fixture, json!({})), "WINEPREFIX")["effective"].is_null());
    fixture.shutdown();
}

fn has_line(state: &Value, field: &str, line: &str) -> bool {
    state[field]
        .as_str()
        .unwrap()
        .lines()
        .any(|row| row == line)
}

#[test]
fn graphics_text_shows_real_inheritance_and_round_trips_override_values() {
    const MULTILINE: &str = r#"MULTILINE="one=two\nthree\r\n\\four""#;
    const PATH: &str = r"FIXTURE_PATH=C:\Games\new=folder\";
    const QUOTED: &str = r#"QUOTED="\"starts with a quote""#;
    let mut fixture = Fixture::new("graphics-text");
    fixture.daemon_env.extend([
        (SECRET, INHERITED.into()),
        (OTHER_SECRET, OTHER_INHERITED.into()),
        ("ENABLE_GAMESCOPE_WSI", "fixture-inherited-wsi".into()),
        ("RUST_LOG", "debug".into()),
    ]);
    #[cfg(unix)]
    fixture
        .daemon_env
        .push(("WINEPREFIX", "/fixture/inherited".into()));
    fixture.start();

    let initial = result(&fixture, "launch.graphics_text", json!({}));
    assert!(initial["devices"].is_array());
    assert_eq!(initial["gpu"], "");
    assert_eq!(initial["overrides"], "");
    let inherited = format!("{SECRET}={INHERITED}");
    assert!(has_line(&initial, "environment", &inherited));
    assert!(has_line(&initial, "effective", &inherited));
    assert!(has_line(
        &initial,
        "effective",
        "ENABLE_GAMESCOPE_WSI=fixture-inherited-wsi"
    ));
    #[cfg(unix)]
    {
        assert!(has_line(
            &initial,
            "environment",
            "WINEPREFIX=/fixture/inherited"
        ));
        assert!(
            !initial["effective"]
                .as_str()
                .unwrap()
                .lines()
                .any(|row| row.starts_with("WINEPREFIX="))
        );
    }

    let draft = format!("{PATH}\n{MULTILINE}\n{QUOTED}\n{NEW_VARIABLE}=\nunset {SECRET}\n");
    let updated = result(
        &fixture,
        "launch.graphics_text_set",
        json!({ "baseline": "", "draft": draft }),
    );
    assert_eq!(updated["environment"], initial["environment"]);
    assert!(!has_line(&updated, "effective", &inherited));
    assert!(has_line(&updated, "overrides", &format!("unset {SECRET}")));
    for line in [PATH, MULTILINE, QUOTED, &format!("{NEW_VARIABLE}=")] {
        assert!(has_line(&updated, "effective", line));
        assert!(has_line(&updated, "overrides", line));
    }
    let multiline = graphics(&fixture, json!({ "reveal": "MULTILINE" }));
    assert_eq!(
        row(&multiline, "MULTILINE")["effective"],
        "one=two\nthree\r\n\\four"
    );
    let stored = std::fs::read_to_string(fixture.dir.join("config.toml")).unwrap();
    assert!(!stored.contains(OTHER_SECRET));
    assert!(!stored.contains(OTHER_INHERITED));

    // GPU 和文本差异为互斥参数，自动 GPU 保存直接返回完整文本快照。
    let malformed = fixture.rpc(
        "launch.graphics_text_set",
        json!({ "gpu": "", "baseline": "", "draft": draft }),
    );
    assert_eq!(malformed["error"]["code"], -32602);
    let cleared = result(&fixture, "launch.graphics_text_set", json!({ "gpu": "" }));
    assert_eq!(cleared["gpu"], "");
    assert_eq!(cleared["overrides"], updated["overrides"]);
    let malformed = fixture.rpc(
        "launch.graphics_text_set",
        json!({ "baseline": "", "draft": format!("{SECRET}=\"{OVERRIDE}\\u0000\"") }),
    );
    assert_eq!(malformed["error"]["code"], -32602);
    assert!(!malformed.to_string().contains(OVERRIDE));

    fixture.shutdown();
    let log = fixture.logs();
    assert!(log.contains("launch.graphics_text_set"));
    for secret in [SECRET, OTHER_SECRET, INHERITED, OTHER_INHERITED, OVERRIDE] {
        assert!(!log.contains(secret));
    }
    fixture.start();
    let restored = result(&fixture, "launch.graphics_text", json!({}));
    assert_eq!(restored["overrides"], cleared["overrides"]);
    let inherited_again = result(
        &fixture,
        "launch.graphics_text_set",
        json!({ "baseline": restored["overrides"], "draft": "" }),
    );
    assert_eq!(inherited_again["overrides"], "");
    assert!(has_line(&inherited_again, "effective", &inherited));
    fixture.shutdown();
}

#[test]
fn graphics_text_merges_disjoint_stale_drafts_and_rejects_conflicts_atomically() {
    let mut fixture = Fixture::new("graphics-text-merge");
    fixture.start();
    let old = format!("{SECRET}=first");
    let draft = format!("{old}\n{OTHER_SECRET}=second");
    result(
        &fixture,
        "launch.graphics_text_set",
        json!({ "baseline": "", "draft": old }),
    );
    set(&fixture, SECRET, "set", OVERRIDE);

    let merged = result(
        &fixture,
        "launch.graphics_text_set",
        json!({ "baseline": old, "draft": draft }),
    );
    assert!(has_line(
        &merged,
        "overrides",
        &format!("{SECRET}={OVERRIDE}")
    ));
    assert!(has_line(
        &merged,
        "overrides",
        &format!("{OTHER_SECRET}=second")
    ));
    let conflict = fixture.rpc(
        "launch.graphics_text_set",
        json!({
            "baseline": old, "draft": format!("{NEW_VARIABLE}=must-not-save\n{SECRET}=third")
        }),
    );
    assert!(
        conflict["error"]["message"]
            .as_str()
            .unwrap()
            .contains("其他客户端修改")
    );
    assert!(!conflict.to_string().contains(OVERRIDE));
    let after = result(&fixture, "launch.graphics_text", json!({}));
    assert_eq!(after["overrides"], merged["overrides"]);
    fixture.shutdown();
}

#[cfg(windows)]
#[test]
fn graphics_treats_windows_environment_names_case_insensitively() {
    const LOWER_SECRET: &str = "kotori_test_graphics_token";
    let mut fixture = Fixture::new("graphics-case");
    fixture.daemon_env.push((SECRET, INHERITED.into()));
    fixture.start();

    set(&fixture, LOWER_SECRET, "set", OVERRIDE);
    let state = graphics(&fixture, json!({ "reveal": LOWER_SECRET }));
    assert_eq!(row(&state, SECRET)["inherited"], INHERITED);
    assert_eq!(row(&state, SECRET)["effective"], OVERRIDE);
    assert!(variable(&state, LOWER_SECRET).is_none());
    let state = set(&fixture, SECRET, "inherit", "");
    assert_eq!(row(&state, SECRET)["mode"], "inherit");
    fixture.shutdown();
}
