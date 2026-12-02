use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::{cloud_packages, wait_until, write_script};

const WAIT: Duration = Duration::from_secs(10);

fn install_game(exe: &Path) {
    fs::copy(crate::native::executable(), exe).unwrap();
    crate::helpers::warm_up(exe, "--kotori-warmup");
}

fn configure(fixture: &Fixture, game_dir: &Path, script: &str) -> String {
    fs::create_dir_all(game_dir.join("savedata")).unwrap();
    let exe = game_dir.join("game.exe");
    install_game(&exe);
    // An arbitrary file extension is valid. The OS executes the shebang.
    let launcher = fixture.dir.join("custom launcher.input");
    write_script(
        &launcher,
        &format!("#!/bin/sh\n[ \"$1\" = --kotori-warmup ] && exit 0\n{script}\n"),
    );
    let created = fixture.rpc(
        "game.create",
        json!({
            "name": "Custom Game",
            "game_dir": game_dir,
            "exe_path": exe,
            "custom_launcher": launcher,
            "custom_launcher_enabled": true,
        }),
    );
    let id = created["result"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"));
    let updated = fixture.rpc(
        "game.update",
        json!({
            "id": id,
            "save_paths": ["savedata"],
            "launch_args": ["must-not-reach-launcher"],
            "auto_watch": true,
        }),
    );
    assert_eq!(updated["result"]["success"], true, "{updated}");
    id.to_owned()
}

fn launch(fixture: &Fixture, id: &str) -> String {
    let launched = fixture.rpc("game.launch", json!({"id": id}));
    launched["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{launched}"))
        .to_owned()
}

fn sessions(fixture: &Fixture) -> Vec<Value> {
    let status = fixture.rpc("daemon.status", json!({}));
    status["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("{status}"))
        .clone()
}

fn run_matching_game(exe: &Path, ready: &Path, release: &Path) -> Child {
    Command::new(exe)
        .arg("--game")
        .arg(ready)
        .arg(release)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn launch_hands_off_after_early_exit_and_uploads_once_the_target_exits() {
    let mut fixture = Fixture::new("custom-early-exit");
    let remote = fixture.enable_fake_sync(true);
    let display_probe = fixture.enable_fake_display();
    let game_dir = fixture.dir.join("game");
    fixture.start();
    let id = configure(
        &fixture,
        &game_dir,
        r#"
[ "$#" -eq 0 ] || exit 66
printf '%s' "$#" > launcher-argc
(i=0; while [ ! -e allow-game ]; do
    [ "$i" -lt 400 ] || exit 0
    sleep 0.05; i=$((i + 1))
done; exec ./game.exe --game game-pid finish-game) &
exit 17
"#,
    );
    let credentials = fixture.rpc(
        "sync.set_credentials",
        json!({"key_id": "id", "app_key": "key"}),
    );
    assert_eq!(credentials["result"]["stored"], true, "{credentials}");
    let packages = remote.join(format!("games/{id}"));
    let sid = launch(&fixture, &id);
    assert!(wait_until(WAIT, || game_dir
        .join("launcher-argc")
        .is_file()));
    assert_eq!(
        fs::read_to_string(game_dir.join("launcher-argc")).unwrap(),
        "0"
    );
    // The launcher exited immediately and the target has not started yet.
    std::thread::sleep(Duration::from_millis(450));
    let active = sessions(&fixture);
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0]["session_id"], sid);
    assert_eq!(active[0]["waiting_for_game"], true);
    assert!(active[0]["gamescope_pid"].is_null());
    assert!(!display_probe.exists());
    let duplicate = fixture.rpc("game.launch", json!({"id": id}));
    assert!(
        duplicate["error"]["message"]
            .as_str()
            .is_some_and(|error| error.contains("已有会话")),
        "{duplicate}"
    );

    fs::write(game_dir.join("allow-game"), "").unwrap();
    assert!(wait_until(WAIT, || {
        let pid = fs::read_to_string(game_dir.join("game-pid"))
            .ok()
            .and_then(|text| text.parse::<u32>().ok());
        let active = sessions(&fixture);
        active.len() == 1
            && active[0]["session_id"] == sid
            && pid.is_some()
            && active[0]["gamescope_pid"] == json!(pid)
            && active[0]["waiting_for_game"] == false
    }));
    // Let the automatic watch loop see the same exe on two passes.
    std::thread::sleep(Duration::from_millis(4200));
    assert_eq!(sessions(&fixture).len(), 1);
    fs::write(game_dir.join("savedata/played.sav"), "played").unwrap();
    assert!(cloud_packages(&packages).is_empty());
    fs::write(game_dir.join("finish-game"), "").unwrap();
    assert!(
        wait_until(WAIT, || cloud_packages(&packages).len() == 1),
        "{}",
        fixture.logs()
    );
    assert!(sessions(&fixture).is_empty());
}

#[test]
fn target_exit_ends_the_session_while_the_launcher_is_still_running() {
    let mut fixture = Fixture::new("custom-late-exit");
    let game_dir = fixture.dir.join("game");
    fixture.start();
    let id = configure(
        &fixture,
        &game_dir,
        r#"
[ "$#" -eq 0 ] || exit 66
./game.exe --game game-pid finish-game
i=0
while [ ! -e finish-launcher ]; do
    [ "$i" -lt 400 ] || exit 0
    sleep 0.05; i=$((i + 1))
done
touch launcher-finished
"#,
    );
    let sid = launch(&fixture, &id);
    assert!(wait_until(WAIT, || sessions(&fixture).iter().any(
        |s| s["session_id"] == sid && s["waiting_for_game"] == false
    )));
    fs::write(game_dir.join("finish-game"), "").unwrap();
    assert!(
        wait_until(WAIT, || sessions(&fixture).is_empty()),
        "{}",
        fixture.logs()
    );
    assert!(!game_dir.join("launcher-finished").exists());
    fs::write(game_dir.join("finish-launcher"), "").unwrap();
    assert!(wait_until(WAIT, || game_dir
        .join("launcher-finished")
        .is_file()));
}

#[test]
fn stopping_pending_does_not_claim_or_kill_another_game_with_the_same_name() {
    let mut fixture = Fixture::new("custom-stop-pending");
    let remote = fixture.enable_fake_sync(true);
    let game_dir = fixture.dir.join("game");
    let other = fixture.dir.join("other");
    fs::create_dir(&other).unwrap();
    install_game(&other.join("game.exe"));
    let mut unrelated = run_matching_game(
        &other.join("game.exe"),
        &other.join("pid"),
        &other.join("release"),
    );
    assert!(wait_until(WAIT, || other.join("pid").is_file()));
    fixture.start();
    let id = configure(
        &fixture,
        &game_dir,
        "echo $$ > launcher-pid\nexec /bin/sleep 120",
    );
    let credentials = fixture.rpc(
        "sync.set_credentials",
        json!({"key_id": "id", "app_key": "key"}),
    );
    assert_eq!(credentials["result"]["stored"], true, "{credentials}");
    let sid = launch(&fixture, &id);
    assert!(wait_until(WAIT, || game_dir.join("launcher-pid").is_file()));
    assert_eq!(sessions(&fixture)[0]["waiting_for_game"], true);
    fs::write(game_dir.join("savedata/only-local.sav"), "local").unwrap();
    let stopped = fixture.rpc("game.stop", json!({"session_id": sid}));
    assert_eq!(stopped["result"]["success"], true, "{stopped}");
    assert!(sessions(&fixture).is_empty());
    assert!(unrelated.try_wait().unwrap().is_none());
    fs::write(other.join("release"), "").unwrap();
    assert!(unrelated.wait().unwrap().success());
    assert!(cloud_packages(&remote.join(format!("games/{id}"))).is_empty());
    let log = fixture.rpc("game.launch_log", json!({"id": id}));
    assert!(
        log["result"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("已停止等待目标游戏")),
        "{log}"
    );
    assert!(!fixture.logs().contains("退出后没有上传"));
}

#[test]
fn the_os_reports_unsupported_launcher_formats() {
    let mut fixture = Fixture::new("custom-invalid-format");
    let game_dir = fixture.dir.join("game");
    fixture.start();
    let id = configure(&fixture, &game_dir, "exit 0");
    fs::write(
        fixture.dir.join("custom launcher.input"),
        "plain text without a shebang\n",
    )
    .unwrap();
    let launched = fixture.rpc("game.launch", json!({"id": id}));
    assert!(
        launched["error"]["message"]
            .as_str()
            .is_some_and(|error| error.contains("无法执行自定义启动器")),
        "{launched}"
    );
    assert!(sessions(&fixture).is_empty());
}

#[test]
fn stopping_after_handoff_terminates_only_the_observed_target() {
    let mut fixture = Fixture::new("custom-stop-running");
    let game_dir = fixture.dir.join("game");
    let other = fixture.dir.join("other");
    fs::create_dir(&other).unwrap();
    install_game(&other.join("game.exe"));
    let mut unrelated = run_matching_game(
        &other.join("game.exe"),
        &other.join("pid"),
        &other.join("release"),
    );
    fixture.start();
    let id = configure(
        &fixture,
        &game_dir,
        "./game.exe --game game-pid finish-game &\nexit 0",
    );
    let sid = launch(&fixture, &id);
    assert!(wait_until(WAIT, || sessions(&fixture).iter().any(
        |s| s["session_id"] == sid && s["waiting_for_game"] == false
    )));
    let stopped = fixture.rpc("game.stop", json!({"session_id": sid}));
    assert_eq!(stopped["result"]["success"], true, "{stopped}");
    assert!(wait_until(WAIT, || sessions(&fixture).is_empty()));
    assert!(unrelated.try_wait().unwrap().is_none());
    fs::write(other.join("release"), "").unwrap();
    assert!(unrelated.wait().unwrap().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tracks_a_mapped_pe_inside_an_emulator_host() {
    let mut fixture = Fixture::new("custom-emulator");
    let game_dir = fixture.dir.join("game");
    fixture.start();
    let id = configure(
        &fixture,
        &game_dir,
        "exec ./emulator-host \"$PWD/game.exe\"",
    );
    let mut pe_file = [0; 4096];
    pe_file[..2].copy_from_slice(b"MZ");
    pe_file[60..64].copy_from_slice(&128u32.to_le_bytes());
    pe_file[128..132].copy_from_slice(b"PE\0\0");
    fs::write(game_dir.join("game.exe"), pe_file).unwrap();

    let compile = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("--edition=2024")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/ipc_e2e/custom_launcher/emulator.rs"
        ))
        .arg("-o")
        .arg(game_dir.join("emulator-host"))
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let sid = launch(&fixture, &id);
    let ready = game_dir.join("host-ready");
    assert!(wait_until(WAIT, || ready.is_file()));
    std::thread::sleep(Duration::from_millis(450));
    assert_eq!(sessions(&fixture)[0]["waiting_for_game"], true);
    fs::write(game_dir.join("map-game"), "").unwrap();
    let host_pid = fs::read_to_string(ready).unwrap().parse::<u32>().unwrap();
    assert!(
        wait_until(WAIT, || sessions(&fixture).iter().any(|session| {
            session["session_id"] == sid
                && session["gamescope_pid"] == host_pid
                && session["waiting_for_game"] == false
        })),
        "{}",
        fixture.logs()
    );
    fs::write(game_dir.join("finish-game"), "").unwrap();
    assert!(wait_until(WAIT, || sessions(&fixture).is_empty()));
}
