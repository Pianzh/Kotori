use super::*;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

struct TestDir(PathBuf);

impl TestDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> (TestDir, PathBuf) {
    let dir =
        TestDir(std::env::temp_dir().join(format!("kotori-startup-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(dir.path()).unwrap();
    let socket = dir.path().join("daemon.sock");
    (dir, socket)
}

fn mock(
    socket: &Path,
    mut reply: impl FnMut(&Value) -> (Value, bool) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let socket = socket.to_owned();
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        'serve: loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let (mut response, stop) = reply(&request);
                response["jsonrpc"] = json!("2.0");
                response["id"] = request["id"].clone();
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                if stop {
                    break 'serve;
                }
            }
        }
        drop(listener);
        std::fs::remove_file(socket).unwrap();
    })
}

fn result(body: Value) -> (Value, bool) {
    (json!({"result": body}), false)
}

fn old_status() -> Value {
    json!({"running": true, "sessions": []})
}

#[tokio::test]
async fn editing_overrides_does_not_send_the_daemon_environment_back() {
    let (_dir, socket) = fixture();
    let server = mock(&socket, |request| {
        let saving = request["method"] == "launch.graphics_text_set";
        let overrides = if saving {
            assert_eq!(
                request["params"],
                json!({"baseline":"", "draft":"OPTION=on"})
            );
            "OPTION=on"
        } else {
            assert_eq!(request["method"], "launch.graphics_text");
            ""
        };
        (
            json!({"result": {"devices":[], "gpu":"", "environment":"SESSION=from_daemon",
                   "effective":"SESSION=from_daemon", "overrides":overrides}}),
            saving,
        )
    });
    let (mut app, _) = App::new();
    app.daemon_socket = socket;
    app.daemon_startup = StartupState::Ready;
    app.tab = Tab::Settings;
    for message in [
        Message::GraphicsReload,
        Message::GraphicsOverrides(String::new(), "OPTION=on".into()),
    ] {
        let task = app.update(message).into_effects().pop().unwrap();
        assert!(app.update(task.await).into_effects().is_empty());
        assert_eq!(app.graphics.snapshot.environment, "SESSION=from_daemon");
    }
    assert_eq!(app.graphics.snapshot.overrides, "OPTION=on");
    server.await.unwrap();
}

#[tokio::test]
async fn switching_tabs_reads_the_daemon_cache_without_scheduling_another_read() {
    let (dir, socket) = fixture();
    let mut methods = Vec::new();
    let server = mock(&socket, move |request| {
        let method = request["method"].as_str().unwrap();
        methods.push(method.to_owned());
        let body = match method {
            "daemon.status" => json!({"running": true, "protocol_revision": PROTOCOL_REVISION}),
            "game.list" => json!({"games": []}),
            "sync.cloud_cache" => json!({"indexed": false, "games": [], "from_cache": true}),
            other => panic!("切页不应调用 {other}"),
        };
        let done = methods.len() == 4;
        if done {
            assert_eq!(
                methods,
                [
                    "daemon.status",
                    "sync.cloud_cache",
                    "daemon.status",
                    "game.list"
                ]
            );
        }
        (json!({"result": body}), done)
    });
    let (mut app, _) = App::new();
    app.daemon_socket = socket;
    app.daemon_startup = StartupState::Ready;
    app.background_start_sent = true;
    for tab in [Tab::Cloud, Tab::Games] {
        let reads = app.update(Message::TabChanged(tab)).into_effects();
        assert_eq!(reads.len(), 2);
        for read in reads {
            assert!(
                app.update(read.await).into_effects().is_empty(),
                "切页读取不应续期"
            );
        }
        if tab == Tab::Cloud {
            assert!(app.cloud.ok, "{:?}", app.cloud.msg);
        }
    }
    server.await.unwrap();
    drop(dir);
}

#[tokio::test]
async fn absent_daemon_is_started_and_must_pass_the_handshake() {
    let (dir, socket) = fixture();
    let paused = AtomicBool::new(false);
    let failure = connect_with(&socket, dir.path(), &paused, || async {
        mock(&socket, |request| {
            assert_eq!(request["method"], "daemon.status");
            (json!({"result": old_status()}), true)
        });
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(failure.contains("服务协议仍不兼容"), "{failure}");
}

#[tokio::test]
async fn idle_legacy_is_replaced_once_and_the_same_or_newer_protocol_is_kept() {
    let (dir, socket) = fixture();
    std::fs::write(dir.path().join("stage-notes"), "notes").unwrap();
    std::fs::create_dir(dir.path().join("stage-tmp")).unwrap();
    let uuid_file = format!("stage-{}", uuid::Uuid::new_v4().simple());
    std::fs::write(dir.path().join(uuid_file), "not a staging directory").unwrap();
    let old = mock(&socket, |request| match request["method"].as_str() {
        Some("daemon.status") => result(old_status()),
        Some("daemon.shutdown") => (json!({"result": {"success": true}}), true),
        method => panic!("握手前收到普通请求：{method:?}"),
    });
    let paused = AtomicBool::new(false);
    let booted = connect_with(&socket, dir.path(), &paused, || async {
        assert!(!socket.exists(), "旧端点必须先释放");
        mock(&socket, |request| match request["method"].as_str() {
            Some("daemon.status") => {
                result(json!({"running": true, "protocol_revision": PROTOCOL_REVISION + 1}))
            }
            Some("game.list") => result(json!({"games": []})),
            method => panic!("更高修订收到不应发送的请求：{method:?}"),
        });
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(booted, StartupOutcome::Ready(games) if games.is_empty()));
    old.await.unwrap();
    assert!(matches!(
        connect_with(&socket, dir.path(), &paused, || async {
            panic!("不应重启新版")
        })
        .await
        .unwrap(),
        StartupOutcome::Ready(_)
    ));
}

#[tokio::test]
async fn busy_sync_sessions_and_a_second_gui_do_not_trigger_shutdown() {
    for info in [
        json!({"running": true, "sessions": [{"session_id": "watching"}]}),
        json!({"running": true, "protocol_revision": 2, "sessions": [{"session_id": "playing"}]}),
        json!({"running": true, "sessions": [], "background_sync": {"running": true}}),
        old_status(),
    ] {
        let (dir, socket) = fixture();
        let staging = dir
            .path()
            .join(format!("stage-{}", uuid::Uuid::new_v4().simple()));
        if info == old_status() {
            std::fs::create_dir(&staging).unwrap();
        }
        let server = mock(&socket, move |request| {
            assert_eq!(request["method"], "daemon.status");
            result(info.clone())
        });
        let paused = AtomicBool::new(false);
        let lock = crate::daemon::try_gui_startup_lock(&socket)
            .unwrap()
            .unwrap();
        let outcome = connect_with(&socket, dir.path(), &paused, || async {
            panic!("不应启动第二个实例")
        })
        .await
        .unwrap();
        assert!(
            matches!(outcome, StartupOutcome::Deferred(reason) if reason.contains("另一个界面"))
        );
        drop(lock);
        let outcome = connect_with(&socket, dir.path(), &paused, || async {
            panic!("忙时不能重启")
        })
        .await
        .unwrap();
        assert!(matches!(outcome, StartupOutcome::Busy), "{outcome:?}");
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        std::fs::remove_file(&socket).unwrap();
    }
}

#[tokio::test]
async fn a_failed_replacement_is_not_restarted_again_by_navigation() {
    let (dir, socket) = fixture();
    let old = mock(&socket, |request| match request["method"].as_str() {
        Some("daemon.status") => result(old_status()),
        Some("daemon.shutdown") => (json!({"result": {"success": true}}), true),
        method => panic!("意外请求：{method:?}"),
    });
    let result = connect_with(&socket, dir.path(), &AtomicBool::new(false), || async {
        Err("模拟启动失败".into())
    })
    .await;
    old.await.unwrap();
    let (mut app, _) = App::new();
    app.daemon_socket = socket;
    app.update(Message::DaemonStartupFinished(result));
    assert_eq!(app.daemon_startup, StartupState::Failed);
    assert_eq!(app.service_msg.as_deref(), Some("模拟启动失败"));
    assert!(!app.background_start_sent);
    assert!(
        app.update(Message::DaemonStartupRequested)
            .into_effects()
            .is_empty()
    );
    let mut effects = app
        .update(Message::TabChanged(Tab::Settings))
        .into_effects();
    assert!(matches!(
        effects.remove(0).await,
        Message::StatusLoaded(Err(_))
    ));
    assert_eq!(app.daemon_startup, StartupState::Failed);
}

#[tokio::test]
async fn manual_pause_during_idle_check_does_not_restart_the_old_daemon() {
    let (dir, socket) = fixture();
    let paused = Arc::new(AtomicBool::new(false));
    let pause_after_status = paused.clone();
    let old = mock(&socket, move |request| {
        assert_eq!(request["method"], "daemon.status");
        pause_after_status.store(true, Ordering::Release);
        result(old_status())
    });
    let outcome = connect_with(&socket, dir.path(), &paused, || async {
        panic!("手动暂停后不应重新启动")
    })
    .await
    .unwrap();
    assert!(matches!(outcome, StartupOutcome::Deferred(reason) if reason.contains("已暂停")));
    old.abort();
    assert!(old.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn legacy_rejects_only_whitelist_requests_and_current_rpc_errors_are_preserved() {
    let (_dir, socket) = fixture();
    let old = mock(&socket, |request| match request["method"].as_str() {
        Some("daemon.status") => result(old_status()),
        Some("game.update") => {
            assert_eq!(request["params"]["save_paths"][0]["kind"], "relative");
            result(json!({"ok": true}))
        }
        method => panic!("旧版本收到白名单请求：{method:?}"),
    });
    let game = crate::ui::test_support::ui_game();
    let mut draft = Draft::from_game(&game);
    draft.save_paths = vec![SavePathDraft {
        kind: "root_whitelist".into(),
        path: ".".into(),
        rules: vec![crate::config::RootSaveRule::File {
            path: "save.dat".into(),
        }],
        ..Default::default()
    }];
    let (mut app, _) = App::new();
    app.daemon_socket = socket.clone();
    app.selected = Some(draft.game_id.clone());
    app.games = vec![game];
    app.draft = Some(draft.clone());
    use crate::ui::root_saves::RootSaveEvent;
    let effect = app
        .update_root_saves(RootSaveEvent::Preview)
        .into_effects()
        .pop()
        .unwrap();
    let message = effect.await;
    assert!(
        matches!(&message, Message::RootSave(RootSaveEvent::Previewed(_, Err(error))) if error == ROOT_UNSUPPORTED)
    );
    app.update(message);
    let preview = &app.draft.as_ref().unwrap().root_save_editor.preview;
    assert!(preview.as_ref().unwrap().text.contains(ROOT_UNSUPPORTED));
    let task = app.update(Message::SaveGroup(SaveScope::Saves));
    let message = task.into_effects().pop().unwrap().await;
    assert!(matches!(&message, Message::ProfileSaved(_, Err(error)) if error == ROOT_UNSUPPORTED));
    app.update(message);
    assert_eq!(app.draft.as_ref().unwrap().save_paths, draft.save_paths);
    assert!(app.draft.as_ref().unwrap().save_paths_changed());

    draft.save_paths = vec![SavePathDraft {
        kind: "relative".into(),
        path: "saves".into(),
        ..Default::default()
    }];
    save_profile(&socket, draft, SaveScope::Saves)
        .await
        .unwrap();
    old.abort();
    assert!(old.await.unwrap_err().is_cancelled());
    std::fs::remove_file(&socket).unwrap();
    let current = mock(&socket, |request| match request["method"].as_str() {
        Some("daemon.status") => {
            result(json!({"running": true, "protocol_revision": PROTOCOL_REVISION}))
        }
        Some("game.preview_root_saves") => (
            json!({"error": {"code": -32602, "message": "白名单规则无效"}}),
            true,
        ),
        method => panic!("意外请求：{method:?}"),
    });
    assert_eq!(
        root_save_call(&socket, "game.preview_root_saves", Default::default())
            .await
            .unwrap_err(),
        "白名单规则无效"
    );
    current.await.unwrap();
}
