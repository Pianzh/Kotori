use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::fixture::Fixture;
use super::helpers::{cloud_packages, wait_until, write_script};

const GAME_WAIT: &str = r#"
# The fake gamescope process must not sit in wait4, which is how Kotori
# recognizes a wedged real gamescope. Replace the shell before waiting.
[ "$RUNTIME_TEST_ENGINE" = gamescope ] && exec /bin/sleep 20
# In the natural-exit case the test releases the game after changing the default.
# Bound the wait so a failed assertion does not leave a process behind.
for attempt in 1 2 3 4 5 6 7 8 9 10; do
    [ -e "$RUNTIME_TEST_RELEASE" ] && exit 0
    /bin/sleep 1
done
exit 0
"#;

#[test]
fn custom_wine_works_directly_and_inside_gamescope() {
    check_launches("wine");
}

#[test]
fn proton_initializes_once_then_runs_directly_and_inside_gamescope() {
    check_launches("proton");
}

#[test]
fn exit_upload_pauses_when_a_running_proton_game_switches_to_a_wine_save_root() {
    let mut fixture = Fixture::new("runtime-exit-save-root");
    let remote = fixture.enable_fake_sync(true);
    let release = fixture.dir.join("release-game");
    let wine = fixture.dir.join("custom Wine/wine");
    let proton = fixture.dir.join("custom Proton");
    let wine_prefix = fixture.dir.join("wine prefix");
    let wine_saves = wine_prefix.join("drive_c/users/wineuser/AppData/Roaming/Game");
    fs::create_dir_all(&wine_saves).unwrap();
    fs::write(wine_saves.join("save.dat"), b"different Wine save").unwrap();
    install_runtimes(&wine, &proton, &fixture.dir.join("gamescope wrapper"));
    fixture.envs.extend([
        ("WINEPREFIX".into(), wine_prefix.display().to_string()),
        (
            "RUNTIME_TEST_LOG".into(),
            fixture.dir.join("runtime.log").display().to_string(),
        ),
        ("RUNTIME_TEST_RELEASE".into(), release.display().to_string()),
        ("RUNTIME_TEST_ENGINE".into(), "direct".into()),
    ]);
    fixture.start();
    let wine_id = register(&fixture, "wine", &wine);
    let proton_id = register(&fixture, "proton", &proton);
    set_default(&fixture, &proton_id);
    rpc_ok(
        &fixture,
        "sync.set_credentials",
        json!({"key_id":"id", "app_key":"key"}),
    );

    let exe = fixture.dir.join("runtime-save-probe.exe");
    fs::write(&exe, b"game").unwrap();
    let game = rpc_ok(
        &fixture,
        "game.create",
        json!({"name":"Runtime Saves", "exe_path":exe}),
    );
    let id = game["id"].as_str().unwrap();
    rpc_ok(
        &fixture,
        "game.update",
        json!({
            "id":id, "auto_watch":false, "direct_launch":true,
            "save_paths":[{"kind":"windows", "path":"%APPDATA%\\Game"}],
        }),
    );
    let launched = rpc_ok(&fixture, "game.launch", json!({"id":id}));
    let proton_prefix = Path::new(launched["wine_prefix"].as_str().unwrap());
    assert!(proton_prefix.starts_with(fixture.dir.join("data/compatdata")));
    let proton_saves = proton_prefix.join("drive_c/users/steamuser/AppData/Roaming/Game");
    assert_eq!(
        launched["sync_pull"]["decision"], "upload_later",
        "{launched}"
    );

    set_default(&fixture, &wine_id);
    fs::write(proton_saves.join("save.dat"), b"just played in Proton").unwrap();
    fs::write(release, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || fixture
            .logs()
            .contains("save_root_changed")),
        "{}",
        fixture.logs()
    );
    assert!(cloud_packages(&remote.join(format!("games/{id}"))).is_empty());
}

fn check_launches(kind: &str) {
    let mut fixture = Fixture::new(&format!("runtime-{kind}"));
    let probe = fixture.dir.join("runtime.log");
    let release = fixture.dir.join("release-game");
    let wine = fixture.dir.join("custom Wine/wine");
    let proton = fixture.dir.join("custom Proton");
    let gamescope = fixture.dir.join("gamescope wrapper");
    let system_server = fixture.dir.join("bin/system-wineserver");
    install_runtimes(&wine, &proton, &gamescope);
    install_server(&system_server, "unexpected-system-server");

    let bin = fixture.dir.join("bin");
    fs::remove_file(bin.join("wine")).unwrap();
    fixture.envs.extend([
        ("PATH".into(), bin.display().to_string()),
        (
            "KOTORI_WINESERVER".into(),
            system_server.display().to_string(),
        ),
        ("STEAM_COMPAT_DATA_PATH".into(), String::new()),
        ("RUNTIME_TEST_LOG".into(), probe.display().to_string()),
        ("RUNTIME_TEST_RELEASE".into(), release.display().to_string()),
        ("RUNTIME_TEST_ENGINE".into(), "direct".into()),
    ]);
    fixture.start();
    rpc_ok(&fixture, "gamescope.set_path", json!({"path":gamescope}));

    assert_eq!(wine_check(&fixture)["state"], "missing");
    let wine_id = register(&fixture, "wine", &wine);
    let proton_id = register(&fixture, "proton", &proton);
    let (runtime, other, runtime_path, server) = if kind == "wine" {
        (
            &wine_id,
            &proton_id,
            &wine,
            wine.with_file_name("wineserver"),
        )
    } else {
        (
            &proton_id,
            &wine_id,
            &proton,
            proton.join("files/bin/wineserver"),
        )
    };
    set_default(&fixture, runtime);
    let check = wine_check(&fixture);
    assert_eq!(check["state"], "ready", "{check}");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains(runtime_path.to_str().unwrap()), "{check}");
    if kind == "wine" {
        assert!(detail.contains("wine-custom-42"), "{check}");
    }
    assert!(!probe.exists(), "环境探测执行了 Proton 启动器");

    let exe = fixture.dir.join(format!("{kind} probe.exe"));
    fs::write(&exe, b"").unwrap();
    let created = rpc_ok(
        &fixture,
        "game.create",
        json!({"name":"Runtime Probe", "exe_path":exe}),
    );
    let game = created["id"].as_str().unwrap();
    let root = fixture.dir.join("prefix root");
    let prefix = if kind == "wine" {
        root.clone()
    } else {
        root.join("pfx")
    };
    if kind == "wine" {
        fs::create_dir_all(prefix.join("drive_c")).unwrap();
    }
    rpc_ok(
        &fixture,
        "wine.runtime_set",
        json!({"action":"save", "id":runtime, "name":kind, "kind":kind, "path":runtime_path, "prefix":root}),
    );
    rpc_ok(
        &fixture,
        "game.update",
        json!({
            "id":game, "launch_args":["arg with spaces"], "auto_watch":false,
        }),
    );

    let mut expected = Vec::new();
    for (direct, engine) in [(true, "direct"), (false, "gamescope")] {
        // The direct session inherits the global default. The gamescope session
        // explicitly overrides a different global default.
        rpc_ok(
            &fixture,
            "game.update",
            json!({
                "id":game, "direct_launch":direct, "wine_runtime": (!direct).then_some(runtime),
            }),
        );
        let result = rpc_ok(&fixture, "game.launch", json!({"id":game}));
        let session = result["session_id"].as_str().unwrap();
        assert_eq!(result["wine_prefix"], json!(prefix), "{result}");
        let compatdata = if kind == "proton" {
            root.to_str().unwrap()
        } else {
            ""
        };
        if kind == "proton" && direct {
            expected.push(format!(
                "init|{compatdata}|{}|1|{compatdata}",
                prefix.display()
            ));
            assert!(prefix.join("drive_c").is_dir());
        }
        expected.push(format!(
            "{kind}|{engine}|{}|{compatdata}|{}|2|{}|arg with spaces",
            prefix.display(),
            server.display(),
            exe.display(),
        ));
        assert_probe(&fixture, &probe, &expected);

        set_default(&fixture, if direct { other } else { "system" });
        if direct {
            fs::write(&release, b"").unwrap();
        } else {
            rpc_ok(&fixture, "game.stop", json!({"session_id":session}));
        }
        let cleanup = format!("{kind}-server|{}|-k", prefix.display());
        assert!(wait_until(Duration::from_secs(6), || {
            let status = rpc_ok(&fixture, "daemon.status", Value::Null);
            let session_gone = status["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["session_id"] != session);
            let server_called = fs::read_to_string(&probe)
                .unwrap()
                .lines()
                .skip(expected.len())
                .any(|line| line == cleanup);
            session_gone && server_called
        }));
        // Explicit gamescope stop and its exit watcher can both close the prefix.
        // Every cleanup call must still use the server captured at launch.
        let log = fs::read_to_string(&probe).unwrap();
        let calls: Vec<_> = log.lines().skip(expected.len()).collect();
        assert!(
            !calls.is_empty() && calls.iter().all(|call| *call == cleanup),
            "{log}"
        );
        expected.extend(calls.into_iter().map(str::to_owned));
        if direct {
            fs::remove_file(&release).unwrap();
        }
    }
}

fn install_runtimes(wine: &Path, proton: &Path, gamescope: &Path) {
    fs::create_dir_all(wine.parent().unwrap()).unwrap();
    let proton_bin = proton.join("files/bin");
    fs::create_dir_all(&proton_bin).unwrap();
    write_script(
        wine,
        &format!(
            r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
[ "$1" = --version ] && {{ echo wine-custom-42; exit 0; }}
printf 'wine|%s|%s|%s|%s|%s|%s|%s\n' "$RUNTIME_TEST_ENGINE" "$WINEPREFIX" "$STEAM_COMPAT_DATA_PATH" "$WINESERVER" "$#" "$1" "$2" >> "$RUNTIME_TEST_LOG"
{GAME_WAIT}"#
        ),
    );
    write_script(
        &proton.join("proton"),
        &format!(
            r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
action="$1"
shift
case "$action" in
    getcompatpath)
        printf 'init|%s|%s|%s|%s\n' "$STEAM_COMPAT_DATA_PATH" "$WINEPREFIX" "$#" "$1" >> "$RUNTIME_TEST_LOG"
        /bin/mkdir -p "$STEAM_COMPAT_DATA_PATH/pfx/drive_c/users/steamuser/AppData/Roaming/Game"
        exit $?
        ;;
    runinprefix)
        printf 'proton|%s|%s|%s|%s|%s|%s|%s\n' "$RUNTIME_TEST_ENGINE" "$WINEPREFIX" "$STEAM_COMPAT_DATA_PATH" "$WINESERVER" "$#" "$1" "$2" >> "$RUNTIME_TEST_LOG"
        ;;
    *)
        printf 'unexpected-proton-command|%s\n' "$action" >> "$RUNTIME_TEST_LOG"
        exit 2
        ;;
esac
{GAME_WAIT}"#
        ),
    );
    write_script(&proton_bin.join("wine"), "#!/bin/sh\nexit 0\n");
    install_server(&wine.with_file_name("wineserver"), "wine-server");
    install_server(&proton_bin.join("wineserver"), "proton-server");
    write_script(
        gamescope,
        r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
[ "$1" = --version ] && { echo 'gamescope version 3.16.42'; exit 0; }
export RUNTIME_TEST_ENGINE=gamescope
while [ "$#" -gt 0 ]; do
    if [ "$1" = -- ]; then
        shift
        exec "$@"
    fi
    shift
done
exit 2
"#,
    );
}

fn install_server(path: &Path, name: &str) {
    write_script(
        path,
        &format!(
            r#"#!/bin/sh
[ "$1" = --kotori-warmup ] && exit 0
printf '{name}|%s|%s\n' "$WINEPREFIX" "$*" >> "$RUNTIME_TEST_LOG"
"#
        ),
    );
}

fn assert_probe(fixture: &Fixture, probe: &Path, expected: &[String]) {
    let expected = format!("{}\n", expected.join("\n"));
    assert!(
        wait_until(Duration::from_secs(6), || {
            fs::read_to_string(probe).is_ok_and(|actual| actual == expected)
        }),
        "expected:\n{expected}\nactual:\n{}\ndaemon:\n{}",
        fs::read_to_string(probe).unwrap_or_default(),
        fixture.logs()
    );
}

fn register(fixture: &Fixture, kind: &str, path: &Path) -> String {
    let response = rpc_ok(
        fixture,
        "wine.runtime_set",
        json!({"action":"save", "kind":kind, "name":kind, "path":path}),
    );
    response["runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|runtime| runtime["kind"] == kind)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn set_default(fixture: &Fixture, id: &str) {
    rpc_ok(
        fixture,
        "wine.runtime_set",
        json!({"action":"default", "id":id}),
    );
    let runtimes = rpc_ok(fixture, "wine.runtimes", Value::Null);
    assert_eq!(runtimes["default_runtime"], id, "{runtimes}");
}

fn wine_check(fixture: &Fixture) -> Value {
    let report = rpc_ok(fixture, "env.report", Value::Null);
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "wine")
        .unwrap()
        .clone()
}

fn rpc_ok(fixture: &Fixture, method: &str, params: Value) -> Value {
    let response = fixture.rpc(method, params);
    response
        .get("result")
        .unwrap_or_else(|| panic!("{method}: {response}"))
        .clone()
}
