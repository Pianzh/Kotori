//! 查看器只在进入、切换日志类型或手动刷新时读取。

use serde_json::json;
use slint::ComponentHandle;

use super::{AppWindow, LogBoard, with_ui};
use crate::logs::KotoriLog;

pub(super) fn install(window: &AppWindow) {
    let board = window.global::<LogBoard>();
    board.on_open_wine(|id| {
        with_ui(|ui| {
            let board = ui.window.global::<LogBoard>();
            board.set_game_id(id);
            board.set_mode(1);
            board.set_text("".into());
        });
        refresh();
    });
    board.on_open_kotori(|| {
        with_ui(|ui| {
            let board = ui.window.global::<LogBoard>();
            board.set_mode(2);
            board.set_source(0);
            board.set_text("".into());
        });
        refresh();
    });
    board.on_choose_source(|source| {
        if !(0..=2).contains(&source) {
            return;
        }
        with_ui(|ui| {
            let board = ui.window.global::<LogBoard>();
            board.set_source(source);
            board.set_text("".into());
        });
        refresh();
    });
    board.on_refresh(refresh);
    board.on_close(|| {
        with_ui(|ui| {
            let board = ui.window.global::<LogBoard>();
            board.set_request(board.get_request().wrapping_add(1));
            board.set_mode(0);
            board.set_game_id("".into());
            board.set_status("".into());
            board.set_text("".into());
            board.set_loading(false);
        });
    });
}

fn refresh() {
    with_ui(|ui| {
        let board = ui.window.global::<LogBoard>();
        let mode = board.get_mode();
        if mode == 0 {
            return;
        }
        let request = board.get_request().wrapping_add(1);
        board.set_request(request);
        board.set_loading(true);
        board.set_status("正在读取日志…".into());
        let game = board.get_game_id().to_string();
        let source = board.get_source();
        let socket = ui.app.daemon_socket.clone();
        let window = ui.window.as_weak();
        ui.runtime.spawn(async move {
            let result = if mode == 1 {
                let params = json!({ "id": game }).as_object().cloned();
                match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    crate::rpc::call(&socket, "game.launch_log", params),
                )
                .await
                {
                    Ok(Ok(value)) if value["supported"].as_bool() == Some(true) => {
                        Ok(value["text"].as_str().map(str::to_owned))
                    }
                    Ok(Ok(_)) => Err("当前平台不使用 Wine 启动游戏。".into()),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err("读取 Wine 启动日志超时".into()),
                }
            } else {
                kotori_tail(source, &socket).await
            };
            let _ = window.upgrade_in_event_loop(move |window| {
                let board = window.global::<LogBoard>();
                if board.get_request() != request {
                    return;
                }
                board.set_loading(false);
                match result {
                    Ok(Some(text)) if !text.is_empty() => {
                        if board.get_text().as_str() != text {
                            board.set_text(text.into());
                        }
                        board.set_status("".into());
                    }
                    Ok(_) => {
                        board.set_text("".into());
                        board.set_status(
                            if mode == 1 {
                                "还没有这款游戏的 Wine 启动日志。"
                            } else {
                                "这份日志暂无内容。"
                            }
                            .into(),
                        );
                    }
                    Err(error) => {
                        board.set_status(format!("{error}。可点击「刷新日志」重试。").into())
                    }
                }
            });
        });
    });
}

async fn kotori_tail(source: i32, socket: &std::path::Path) -> Result<Option<String>, String> {
    if source == 1
        && let Ok(mut daemon) = crate::rpc::Connection::open(socket).await
    {
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.call("daemon.log", None),
        )
        .await
        .map_err(|_| "读取守护进程日志超时".to_string())??;
        return Ok(reply["text"].as_str().map(str::to_owned));
    }
    let log = match source {
        1 => KotoriLog::Daemon,
        2 => KotoriLog::Crash,
        _ => KotoriLog::Ui,
    };
    tokio::task::spawn_blocking(move || log.tail(crate::logs::startup_dir()))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("读取 Kotori 日志失败：{error}"))
}
