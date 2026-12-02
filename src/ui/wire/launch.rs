use super::*;

pub(super) fn install(window: &AppWindow) {
    let wine = window.global::<WineRuntimesBoard>();
    wine.on_reload(|| wine_edit(WineRuntimeEdit::Reload));
    wine.on_edit(|id| wine_edit(WineRuntimeEdit::Open(id.to_string())));
    wine.on_cancel(|| wine_edit(WineRuntimeEdit::Cancel));
    wine.on_name_edited(|name| wine_edit(WineRuntimeEdit::Name(one_line(&name))));
    wine.on_select_kind(|proton| wine_edit(WineRuntimeEdit::Kind(proton)));
    wine.on_path_edited(|path| wine_edit(WineRuntimeEdit::Path(one_line(&path))));
    wine.on_prefix_edited(|path| wine_edit(WineRuntimeEdit::Prefix(one_line(&path))));
    wine.on_save(|| wine_edit(WineRuntimeEdit::Save));
    wine.on_delete(|id| wine_edit(WineRuntimeEdit::Delete(id.to_string())));
    wine.on_choose_default(|id| wine_edit(WineRuntimeEdit::Default(id.to_string())));
    wine.on_browse(|| {
        let editor = with_ui(|ui| ui.app.wine_runtime_form.editor_generation);
        dispatch(Message::PickPath(PathTarget::WineRuntime(editor)));
    });
    wine.on_browse_prefix(|| {
        let editor = with_ui(|ui| ui.app.wine_runtime_form.editor_generation);
        dispatch(Message::PickPath(PathTarget::WineRuntimePrefix(editor)));
    });

    let game = window.global::<GameLaunchBoard>();
    game.on_load_runtimes(|| wine_edit(WineRuntimeEdit::Reload));
    game.on_choose_runtime(|id| game_edit(GameLaunchEdit::WineRuntime(id.to_string())));
    game.on_path_edited(|path| game_edit(GameLaunchEdit::CustomLauncher(one_line(&path))));
    game.on_toggle_launcher(|enabled| game_edit(GameLaunchEdit::CustomLauncherEnabled(enabled)));
    game.on_browse(|| {
        let view = with_ui(|ui| ui.app.refresh.view_generation);
        dispatch(Message::PickPath(PathTarget::CustomLauncher(view)));
    });
    game.on_save(|| dispatch(Message::SaveGroup(SaveScope::Launch)));
}

fn wine_edit(edit: WineRuntimeEdit) {
    dispatch(Message::WineRuntimeEdit(edit));
}

fn game_edit(edit: GameLaunchEdit) {
    dispatch(Message::GameLaunchEdit(edit));
}
