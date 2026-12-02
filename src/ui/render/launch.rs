//! 设置页运行时表单和单游戏启动设置。

use super::*;

pub(super) fn push(ui: &Ui) {
    let form = &ui.app.wine_runtime_form;
    let board = ui.window.global::<WineRuntimesBoard>();
    let catalog = form.catalog.as_ref();
    let rows: Vec<_> = catalog
        .into_iter()
        .flat_map(|catalog| {
            catalog.runtimes.iter().map(|runtime| WineRuntimeRow {
                id: runtime.id.as_str().into(),
                name: runtime.name.as_str().into(),
                kind: runtime.kind.label().into(),
                path: runtime.path.as_str().into(),
                prefix: runtime.prefix.as_deref().unwrap_or_default().into(),
                is_default: catalog.default_id() == runtime.id,
            })
        })
        .collect();
    if !board.get_rows().iter().eq(rows.iter().cloned()) {
        board.set_rows(ModelRc::new(VecModel::from(rows)));
    }
    push_bool(
        board.get_system_default(),
        catalog.is_some_and(|catalog| catalog.default_id() == SYSTEM_WINE),
        |v| board.set_system_default(v),
    );
    push_bool(
        board.get_available(),
        ui.app.wine_runtimes_available(),
        |v| board.set_available(v),
    );
    push_bool(board.get_busy(), form.busy, |v| board.set_busy(v));
    push_bool(board.get_loaded(), catalog.is_some(), |v| {
        board.set_loaded(v)
    });
    let editor = form.draft.as_ref();
    push_bool(board.get_editing(), editor.is_some(), |v| {
        board.set_editing(v)
    });
    push_bool(
        board.get_editing_existing(),
        editor.is_some_and(|draft| !draft.id.is_empty()),
        |v| board.set_editing_existing(v),
    );
    push_bool(
        board.get_proton(),
        editor.is_some_and(|draft| draft.kind == WineRuntimeKind::Proton),
        |v| board.set_proton(v),
    );
    push_str(
        board.get_name(),
        editor.map_or("", |draft| draft.name.as_str()),
        |v| board.set_name(v),
    );
    push_str(
        board.get_path(),
        editor.map_or("", |draft| draft.path.as_str()),
        |v| board.set_path(v),
    );
    push_str(
        board.get_prefix(),
        editor
            .and_then(|draft| draft.prefix.as_deref())
            .unwrap_or_default(),
        |v| board.set_prefix(v),
    );
    let (message, ok) = form
        .message
        .as_ref()
        .map_or(("", true), |message| (message.text(), message.is_ok()));
    push_str(board.get_message(), message, |v| board.set_message(v));
    push_bool(board.get_message_ok(), ok, |v| board.set_message_ok(v));
    push_game_launch(ui, catalog);
}

fn push_game_launch(ui: &Ui, catalog: Option<&WineRuntimeCatalog>) {
    let board = ui.window.global::<GameLaunchBoard>();
    let Some(draft) = ui.app.draft.as_ref() else {
        return;
    };
    let launch = &draft.launch_setup;
    if cfg!(unix) {
        let (ids, labels, current) = runtime_choices(catalog, &launch.wine_runtime);
        if !board.get_runtime_ids().iter().eq(ids.iter().cloned()) {
            board.set_runtime_ids(strings(ids));
        }
        if !board.get_runtime_labels().iter().eq(labels.iter().cloned()) {
            board.set_runtime_labels(strings(labels));
        }
        push_int(board.get_runtime_index(), current, |v| {
            board.set_runtime_index(v)
        });
    }
    push_str(board.get_path(), &launch.custom_launcher, |v| {
        board.set_path(v)
    });
    push_bool(
        board.get_launcher_enabled(),
        launch.custom_launcher_enabled,
        |v| board.set_launcher_enabled(v),
    );
    push_bool(
        board.get_launcher_saved_enabled(),
        draft.launch_setup_original.custom_launcher_enabled,
        |v| board.set_launcher_saved_enabled(v),
    );
    push_bool(
        board.get_dirty(),
        *launch != draft.launch_setup_original,
        |v| board.set_dirty(v),
    );
    let (message, ok) = ui
        .app
        .launch_save_message
        .as_ref()
        .map_or(("", true), |message| (message.text(), message.is_ok()));
    push_str(board.get_message(), message, |v| board.set_message(v));
    push_bool(board.get_message_ok(), ok, |v| board.set_message_ok(v));
}

fn runtime_choices(
    catalog: Option<&WineRuntimeCatalog>,
    selected: &str,
) -> (Vec<SharedString>, Vec<SharedString>, i32) {
    let follow_global = match catalog {
        Some(catalog) if catalog.default_id() == SYSTEM_WINE => "跟随全局 · 系统 Wine".into(),
        Some(catalog) => catalog.runtime(catalog.default_id()).map_or_else(
            || "跟随全局 · 默认项不可用".into(),
            |runtime| format!("跟随全局 · {}", runtime.name),
        ),
        None => "跟随全局".into(),
    };
    let mut ids = vec![SharedString::default(), SYSTEM_WINE.into()];
    let mut labels = vec![follow_global.into(), "固定使用系统 Wine".into()];
    if let Some(catalog) = catalog {
        for runtime in &catalog.runtimes {
            ids.push(runtime.id.as_str().into());
            labels.push(format!("{} · {}", runtime.name, runtime.kind.label()).into());
        }
    }
    let current = ids
        .iter()
        .position(|id| id.as_str() == selected)
        .unwrap_or_else(|| {
            let index = ids.len();
            ids.push(selected.into());
            labels.push(format!("运行时不可用 · {selected}").into());
            index
        });
    (ids, labels, current as i32)
}
