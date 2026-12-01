//! 从无参数启动的正式 GUI 入口验证 daemon 交接，所有 IPC 均在临时目录内。
//! 本地运行：`scripts/test.sh --offline --test ipc_e2e gui_daemon_upgrade:: -- --ignored`。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::wait_until;

const DISPLAY_SOCKET: &str = "kotori-test-display";

fn isolated<'a>(command: &'a mut Command, home: &Path) -> &'a mut Command {
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("home-data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home)
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}/no-system-bus", home.display()),
        )
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("NIRI_SOCKET")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
}

struct VirtualDisplay(Child);

impl VirtualDisplay {
    fn start(dir: &Path) -> Self {
        let log = dir.join("display.log");
        let stderr = fs::File::create(&log).unwrap();
        let display = Self(
            isolated(&mut Command::new("dbus-run-session"), dir)
                .args([
                    "--",
                    "kwin_wayland",
                    "--virtual",
                    "--socket",
                    DISPLAY_SOCKET,
                    "--no-lockscreen",
                    "--no-global-shortcuts",
                    "--no-kactivities",
                    "--width",
                    "800",
                    "--height",
                    "600",
                ])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(stderr.try_clone().unwrap())
                .stderr(stderr)
                .spawn()
                .expect("启动隔离虚拟显示需要 dbus-run-session 和 kwin_wayland"),
        );
        let socket = dir.join(DISPLAY_SOCKET);
        assert!(
            wait_until(Duration::from_secs(10), || UnixStream::connect(&socket)
                .is_ok()),
            "虚拟显示没启动：{}",
            fs::read_to_string(log).unwrap()
        );
        display
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // 只清理本夹具建立的进程组，包含虚拟合成器及其私有 D-Bus。
        unsafe { libc::kill(-(self.0.id() as libc::pid_t), libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

fn rpc(stream: &mut UnixStream, method: &str, params: Value) -> io::Result<Value> {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

fn connect(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

struct LegacyDaemon {
    stop: Arc<AtomicBool>,
    checked: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LegacyDaemon {
    fn start(fixture: &GuiFixture, sessions: Value) -> Self {
        let socket = fixture.socket().to_owned();
        let config = fixture.fixture.config.clone();
        let lock = fs::File::create(socket.with_extension("lock")).unwrap();
        // 与旧 daemon 一样持有监听锁，直到回复 shutdown 并释放端点。
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let checked = Arc::new(AtomicBool::new(false));
        let saw_status = checked.clone();
        let thread = thread::spawn(move || {
            'listener: while !signal.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("旧 daemon 无法监听：{error}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    let mut response = match request["method"].as_str() {
                        Some("daemon.status") => {
                            saw_status.store(true, Ordering::Relaxed);
                            json!({"result": {
                                "running": true, "games": 1, "sessions": sessions,
                                "config_path": config, "config_pinned": true,
                                "background_auto_sync": false,
                                "background_sync": {"running": false},
                            }})
                        }
                        Some("daemon.shutdown") => json!({"result": {"success": true}}),
                        _ => json!({"error": {"code": -32601, "message": "Method not found"}}),
                    };
                    response["jsonrpc"] = json!("2.0");
                    response["id"] = request["id"].clone();
                    let _ = writeln!(stream, "{response}");
                    if request["method"] == "daemon.shutdown" {
                        break 'listener;
                    }
                }
            }
            fs::remove_file(socket).unwrap();
            drop(listener);
            drop(lock);
        });
        Self {
            stop,
            checked,
            thread: Some(thread),
        }
    }

    fn exited(&self) -> bool {
        self.thread.as_ref().unwrap().is_finished()
    }
}

impl Drop for LegacyDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.thread.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

struct GuiFixture {
    _display: VirtualDisplay,
    fixture: Fixture,
}

impl GuiFixture {
    fn new() -> Self {
        let fixture = Fixture::new("gui-upgrade");
        fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o700)).unwrap();
        let game = fixture.dir.join("game");
        fs::create_dir(&game).unwrap();
        for name in ["game.exe", "SAVE1.DAT", "SAVE042.DAT", "SAVE１.DAT"] {
            fs::write(game.join(name), b"fixture bytes").unwrap();
        }
        let mut config: toml::Value =
            toml::from_str(&fs::read_to_string(&fixture.config).unwrap()).unwrap();
        let demo = config["games"]["demo"].as_table_mut().unwrap();
        demo.insert("game_dir".into(), toml::Value::try_from(&game).unwrap());
        demo.insert(
            "exe_path".into(),
            toml::Value::try_from(game.join("game.exe")).unwrap(),
        );
        config.as_table_mut().unwrap().insert(
            "sync".into(),
            toml::Value::try_from(BTreeMap::from([("enabled", false)])).unwrap(),
        );
        fs::write(&fixture.config, toml::to_string(&config).unwrap()).unwrap();
        let display = VirtualDisplay::start(&fixture.dir);
        Self {
            _display: display,
            fixture,
        }
    }

    fn open(&self, label: &str, snapshot_delay_ms: &str) {
        let dir = &self.fixture.dir;
        let log = dir.join(format!("gui-{label}.log"));
        let image = dir.join(format!("gui-{label}.ppm"));
        let mut gui = isolated(&mut Command::new(env!("CARGO_BIN_EXE_kotori")), dir)
            .env("KOTORI_CONFIG", &self.fixture.config)
            .env("KOTORI_SOCKET", &self.fixture.socket)
            .env("KOTORI_DATA_DIR", dir.join("data"))
            .env("KOTORI_SECRETS_FILE", dir.join("secrets/credentials.enc"))
            .env("KOTORI_SECRET_TOOL", dir.join("no-secret-tool"))
            .env("RUST_LOG", "info,kotori::daemon=debug")
            .env("SLINT_BACKEND", "winit-software")
            .env("WAYLAND_DISPLAY", DISPLAY_SOCKET)
            .env("KOTORI_UI_SNAPSHOT", &image)
            .env("KOTORI_UI_SNAPSHOT_DELAY", snapshot_delay_ms)
            .env_remove("KOTORI_UI_TAB")
            .env_remove("KOTORI_UI_SELECT")
            .env_remove("KOTORI_UI_SEARCH")
            .env_remove("KOTORI_UI_PICK")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let exited = wait_until(Duration::from_secs(20), || {
            gui.try_wait().unwrap().is_some()
        });
        if !exited {
            let _ = gui.kill();
            let _ = gui.wait();
        }
        let output = fs::read_to_string(log).unwrap();
        assert!(exited, "虚拟显示中的 GUI 启动超时：{output}");
        assert!(gui.wait().unwrap().success(), "{output}");
        assert!(image.is_file(), "GUI 没有绘制虚拟窗口：{output}");
    }

    fn socket(&self) -> &Path {
        &self.fixture.socket
    }

    fn library_loads(&self) -> usize {
        fs::read_to_string(self.fixture.dir.join("logs/daemon.log"))
            .unwrap()
            .lines()
            .filter(|line| line.contains("IPC request: game.list"))
            .count()
    }
}

impl Drop for GuiFixture {
    fn drop(&mut self) {
        // 新 daemon 由 GUI 派生，故只能通过自己的临时 socket 请求退出。
        if let Ok(mut stream) = connect(self.socket()) {
            let _ = rpc(&mut stream, "daemon.shutdown", json!({}));
            wait_until(Duration::from_secs(5), || connect(self.socket()).is_err());
        }
    }
}

fn preview(stream: &mut UnixStream) -> io::Result<Value> {
    rpc(
        stream,
        "game.preview_root_saves",
        json!({"id": "demo", "rules": [
            {"kind": "numbered", "path": "SAVE{数字}.DAT"}
        ]}),
    )
}

#[test]
#[ignore = "需要 debug 构建以及隔离虚拟显示（kwin_wayland、dbus-run-session）"]
fn gui_replaces_idle_legacy_daemon_and_reuses_the_replacement() {
    let fixture = GuiFixture::new();
    let old = LegacyDaemon::start(&fixture, json!([]));
    let response = preview(&mut connect(fixture.socket()).unwrap()).unwrap();
    assert_eq!(response["error"]["code"], -32601, "{response}");

    fixture.open("first", "8000");
    assert!(old.exited(), "正常 GUI 启动后旧 daemon 仍在监听");
    let mut connection = connect(fixture.socket()).expect("GUI 启动了可连接的新 daemon");
    let response = preview(&mut connection).unwrap();
    assert_eq!(
        response["result"],
        json!(["SAVE042.DAT", "SAVE1.DAT"]),
        "{response}"
    );

    let loads = fixture.library_loads();
    assert!(loads > 0, "首次启动应从新 daemon 读取游戏库");
    fixture.open("second", "2500");
    assert!(
        fixture.library_loads() > loads,
        "二次启动应复用 daemon 读取游戏库"
    );
    // 保持第一次的已连接 socket；若 GUI 重启过 daemon，该连接无法再返回预览。
    let again = preview(&mut connection).expect("第二次启动应保留原有 daemon 连接");
    assert_eq!(again, response);
}

#[test]
#[ignore = "需要 debug 构建以及隔离虚拟显示（kwin_wayland、dbus-run-session）"]
fn gui_keeps_legacy_daemon_with_an_active_session() {
    let fixture = GuiFixture::new();
    let sessions = json!([{"session_id": "playing", "game_id": "demo", "watch_only": false}]);
    let old = LegacyDaemon::start(&fixture, sessions.clone());
    fixture.open("busy", "4000");
    assert!(
        old.checked.load(Ordering::Relaxed),
        "GUI 没有探测旧 daemon 的状态"
    );
    assert!(!old.exited(), "GUI 不应要求正在管理游戏的旧 daemon 退出");
    let response = rpc(
        &mut connect(fixture.socket()).unwrap(),
        "daemon.status",
        json!({}),
    )
    .unwrap();
    assert_eq!(response["result"]["sessions"], sessions, "{response}");
}
