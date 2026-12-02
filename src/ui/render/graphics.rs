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

    let wine_variable = snapshot
        .variables
        .iter()
        .find(|row| row.owner.as_deref() == Some("wine_prefix"));
    push_str(
        board.get_managed_wine_variable(),
        wine_variable.map_or("", |row| row.name.as_str()),
        |v| board.set_managed_wine_variable(v),
    );
    let rows = snapshot.variables.iter().map(|row| GraphicsVariableRow {
        name: row.name.as_str().into(),
        inherited: environment_value(
            row.inherited.as_deref(),
            row.inherited_present,
            row.sensitive,
        ),
        effective: effective_value(
            row.effective.as_deref(),
            row.effective_present,
            row.sensitive,
            row.owner.as_deref(),
        ),
        edit_value: if row.sensitive {
            SharedString::default()
        } else {
            edit_value(row.effective.as_deref())
        },
        mode_label: match (row.owner.as_deref(), row.mode.as_str()) {
            (Some("wine_prefix"), _) => "按游戏解析",
            (Some("gpu"), _) => "显卡选择生效",
            (Some("gamescope"), "inherit") if !row.inherited_present => "gamescope 默认",
            (_, "set") => "已设置",
            (_, "unset") => "已取消设置",
            _ => "继承",
        }
        .into(),
        owner_note: match row.owner.as_deref() {
            Some("gpu") => "此行随显卡选择调整，手动保存的环境变量覆盖优先。",
            Some("gamescope") => "此变量的默认值 0 仅用于 gamescope 启动。",
            _ => "",
        }
        .into(),
        editable: row.owner.as_deref() != Some("wine_prefix"),
        sensitive: row.sensitive,
    });
    push_rows(board.get_variables(), rows.collect(), |v| {
        board.set_variables(v)
    });

    let revealed = if app.tab == Tab::Settings && available {
        graphics.revealed.as_ref().and_then(|name| {
            snapshot
                .variables
                .iter()
                .find(|row| row.sensitive && row.name == *name)
        })
    } else {
        None
    };
    let revealed = revealed.map_or_else(GraphicsRevealedRow::default, |row| GraphicsRevealedRow {
        name: row.name.as_str().into(),
        inherited: environment_value(row.inherited.as_deref(), row.inherited_present, false),
        effective: effective_value(
            row.effective.as_deref(),
            row.effective_present,
            false,
            row.owner.as_deref(),
        ),
        edit_value: edit_value(row.effective.as_deref()),
    });
    push_eq(board.get_revealed(), revealed, |v| board.set_revealed(v));
}

fn environment_value(value: Option<&str>, present: bool, masked: bool) -> SharedString {
    match value {
        _ if masked && (present || value.is_some()) => "••••（已隐藏）",
        None if present => "非 UTF-8，无法显示",
        None => "未设置",
        Some("") => "（空值）",
        Some(value) => value,
    }
    .into()
}

fn effective_value(
    value: Option<&str>,
    present: bool,
    masked: bool,
    owner: Option<&str>,
) -> SharedString {
    if owner == Some("wine_prefix") {
        "由「Wine 目录（prefix）」设置确定".into()
    } else {
        environment_value(value, present, masked)
    }
}

fn edit_value(value: Option<&str>) -> SharedString {
    value
        .filter(|value| *value != "••••")
        .unwrap_or_default()
        .into()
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
