use super::*;

pub(super) fn push(ui: &Ui) {
    let app = &ui.app;
    let graphics = &app.graphics;
    let board = ui.window.global::<GraphicsBoard>();
    let available = app.daemon_startup == daemon_startup::StartupState::Ready && !app.daemon_paused;
    push_bool(board.get_available(), available, |v| board.set_available(v));
    let connection_message = if app.daemon_paused {
        "守护进程已停止。请先在「后台服务」启动服务。"
    } else if available {
        ""
    } else if app.daemon_startup == daemon_startup::StartupState::Deferred {
        "等待守护进程升级后，可重新读取或修改启动环境。"
    } else if app.daemon_startup == daemon_startup::StartupState::Failed {
        "守护进程未就绪。请在「后台服务」查看状态。"
    } else if app.daemon_connected == Some(false) {
        "尚未连接守护进程。连接后可重新读取或修改启动环境。"
    } else {
        "正在等待守护进程就绪…"
    };
    push_str(board.get_connection_message(), connection_message, |v| {
        board.set_connection_message(v)
    });
    push_bool(board.get_loading(), graphics.loading, |v| {
        board.set_loading(v)
    });
    push_bool(board.get_busy(), graphics.busy, |v| board.set_busy(v));
    push_str(
        board.get_error(),
        graphics.error.as_deref().unwrap_or_default(),
        |v| board.set_error(v),
    );

    push_environment(ui, &board, available);
    let snapshot = &graphics.snapshot;
    let mut ids = vec![SharedString::default()];
    let mut labels = vec![SharedString::from("跟随系统")];
    let mut writable = vec![true];
    for device in snapshot
        .devices
        .iter()
        .filter(|device| !device.id.is_empty())
    {
        ids.push(device.id.as_str().into());
        let capability = match (device.gamescope_supported, device.direct_supported) {
            (true, true) => "gamescope / Wine 直启",
            (true, false) => "仅 gamescope",
            (false, true) => "仅 Wine 直启",
            (false, false) => "已识别，无法指定",
        };
        labels.push(format!("{capability} · {}", device.label).into());
        writable.push(device.gamescope_supported || device.direct_supported);
    }
    let selected = ids.iter().position(|id| id.as_str() == snapshot.gpu);
    let gpu_index = selected.unwrap_or(ids.len());
    if selected.is_none() {
        ids.push(snapshot.gpu.as_str().into());
        labels.push(format!("不可用 · {}", snapshot.gpu).into());
        writable.push(false);
    }
    push_rows(board.get_device_ids(), ids, |v| board.set_device_ids(v));
    push_rows(board.get_device_labels(), labels, |v| {
        board.set_device_labels(v)
    });
    push_rows(board.get_device_writable(), writable, |v| {
        board.set_device_writable(v)
    });
    push_bool(board.get_gpu_missing(), selected.is_none(), |v| {
        board.set_gpu_missing(v)
    });
    push_int(board.get_gpu_index(), gpu_index as i32, |v| {
        board.set_gpu_index(v)
    });
}

fn push_environment(ui: &Ui, board: &GraphicsBoard<'_>, available: bool) {
    let app = &ui.app;
    let graphics = &app.graphics;
    let loaded = app.tab == Tab::Settings && available && graphics.loaded;
    let snapshot = &graphics.snapshot;
    let (environment, effective, overrides) = if loaded {
        (
            snapshot.environment.as_str(),
            snapshot.effective.as_str(),
            snapshot.overrides.as_str(),
        )
    } else {
        ("", "", "")
    };
    push_str(board.get_environment(), environment, |v| {
        board.set_environment(v)
    });
    push_str(board.get_effective(), effective, |v| board.set_effective(v));
    push_str(board.get_overrides(), overrides, |v| board.set_overrides(v));
    push_bool(board.get_loaded(), loaded, |v| board.set_loaded(v));

    let dirty = board.get_draft() != board.get_baseline();
    if loaded {
        // 刷新和显卡回复只更新已保存文本，只有覆盖保存成功才会确认草稿。
        let save_revision = graphics.overrides_saved as i32;
        if !dirty || board.get_save_revision() != save_revision {
            push_str(board.get_baseline(), overrides, |v| board.set_baseline(v));
            push_str(board.get_draft(), overrides, |v| board.set_draft(v));
        }
        push_int(board.get_save_revision(), save_revision, |v| {
            board.set_save_revision(v)
        });
    } else if !dirty {
        push_str(board.get_baseline(), "", |v| board.set_baseline(v));
        push_str(board.get_draft(), "", |v| board.set_draft(v));
    }
}

fn push_rows<T: Clone + PartialEq + 'static>(
    current: ModelRc<T>,
    wanted: Vec<T>,
    set: impl FnOnce(ModelRc<T>),
) {
    if !current.iter().eq(wanted.iter().cloned()) {
        set(ModelRc::new(VecModel::from(wanted)));
    }
}
