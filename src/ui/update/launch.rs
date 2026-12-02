//! 运行时登记的读写，以及单游戏启动设置的草稿。

use super::*;
use serde_json::json;

impl App {
    pub(super) fn load_wine_runtimes(&mut self) -> Task<Message> {
        if !self.wine_runtimes_available() || self.wine_runtime_form.busy {
            return Task::none();
        }
        self.wine_runtime_form.busy = true;
        self.wine_runtime_form.generation = self.wine_runtime_form.generation.wrapping_add(1);
        let generation = self.wine_runtime_form.generation;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                let value = crate::rpc::call(&socket, "wine.runtimes", None).await?;
                serde_json::from_value(value).map_err(|error| error.to_string())
            },
            move |result| Message::WineRuntimeEdit(WineRuntimeEdit::Loaded(generation, result)),
        )
    }

    pub(in crate::ui) fn wine_runtimes_available(&self) -> bool {
        cfg!(unix)
            && !self.daemon_paused
            && self.daemon_startup == daemon_startup::StartupState::Ready
    }

    pub(super) fn update_wine_runtime(&mut self, edit: WineRuntimeEdit) -> Task<Message> {
        let form = &mut self.wine_runtime_form;
        match edit {
            WineRuntimeEdit::Reload => return self.load_wine_runtimes(),
            WineRuntimeEdit::Loaded(generation, result) if form.generation == generation => {
                form.busy = false;
                match result {
                    Ok(catalog) => {
                        form.catalog = Some(catalog);
                        if form
                            .message
                            .as_ref()
                            .is_some_and(|message| !message.is_ok())
                        {
                            form.message = None;
                        }
                    }
                    Err(error) => {
                        form.catalog = None;
                        form.message = Some(FormMsg::error(format!("读取运行时失败：{error}")));
                    }
                }
            }
            WineRuntimeEdit::Changed(generation, close_editor, result)
                if form.generation == generation =>
            {
                form.busy = false;
                match result {
                    Ok(catalog) => {
                        if close_editor {
                            form.draft = None;
                        }
                        form.catalog = Some(catalog);
                        form.message = Some(FormMsg::ok("已保存，下次启动时生效。"));
                        return self.reload_environment();
                    }
                    Err(error) => {
                        form.message = Some(FormMsg::error(format!("保存失败：{error}")));
                    }
                }
            }
            _ if !cfg!(unix) || form.busy => {}
            WineRuntimeEdit::Open(id) => {
                let Some(catalog) = &form.catalog else {
                    return Task::none();
                };
                form.draft = if id.is_empty() {
                    Some(WineRuntime::default())
                } else {
                    catalog.runtime(&id).cloned()
                };
                form.editor_generation = form.editor_generation.wrapping_add(1);
                form.message = None;
            }
            WineRuntimeEdit::Cancel => {
                form.draft = None;
                form.editor_generation = form.editor_generation.wrapping_add(1);
            }
            WineRuntimeEdit::Name(value) => {
                if let Some(draft) = &mut form.draft {
                    draft.name = value;
                }
            }
            WineRuntimeEdit::Kind(proton) => {
                if let Some(draft) = &mut form.draft {
                    draft.kind = if proton {
                        WineRuntimeKind::Proton
                    } else {
                        WineRuntimeKind::Wine
                    };
                    form.editor_generation = form.editor_generation.wrapping_add(1);
                }
            }
            WineRuntimeEdit::Path(value) => {
                if let Some(draft) = &mut form.draft {
                    draft.path = value;
                }
            }
            WineRuntimeEdit::Prefix(value) => {
                if let Some(draft) = &mut form.draft {
                    draft.prefix = (!value.is_empty()).then_some(value);
                    // 关闭先前打开的选择器后，不要覆盖手填或清除的结果。
                    form.editor_generation = form.editor_generation.wrapping_add(1);
                }
            }
            WineRuntimeEdit::Save => {
                let Some(draft) = form.draft.as_ref() else {
                    return Task::none();
                };
                if !draft.name.trim().is_empty() && !draft.path.trim().is_empty() {
                    let params = draft.save_params();
                    return self.change_wine_runtime(params, true);
                }
            }
            WineRuntimeEdit::Delete(id) => {
                if form
                    .catalog
                    .as_ref()
                    .is_some_and(|catalog| catalog.runtime(&id).is_some())
                {
                    let close_editor = form.draft.as_ref().is_some_and(|draft| draft.id == id);
                    let params =
                        crate::rpc::params([("action", json!("delete")), ("id", json!(id))]);
                    return self.change_wine_runtime(params, close_editor);
                }
            }
            WineRuntimeEdit::Default(id) => {
                if form.catalog.as_ref().is_some_and(|catalog| {
                    catalog.default_id() != id
                        && (id == SYSTEM_WINE || catalog.runtime(&id).is_some())
                }) {
                    let params =
                        crate::rpc::params([("action", json!("default")), ("id", json!(id))]);
                    return self.change_wine_runtime(params, false);
                }
            }
            WineRuntimeEdit::Loaded(..) | WineRuntimeEdit::Changed(..) => {}
        }
        Task::none()
    }

    fn change_wine_runtime(
        &mut self,
        params: serde_json::Map<String, Value>,
        close_editor: bool,
    ) -> Task<Message> {
        if !self.wine_runtimes_available() {
            return Task::none();
        }
        let form = &mut self.wine_runtime_form;
        form.busy = true;
        form.editor_generation = form.editor_generation.wrapping_add(1);
        form.generation = form.generation.wrapping_add(1);
        form.message = None;
        let generation = form.generation;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                let value = crate::rpc::call(&socket, "wine.runtime_set", Some(params)).await?;
                serde_json::from_value(value).map_err(|error| error.to_string())
            },
            move |result| {
                Message::WineRuntimeEdit(WineRuntimeEdit::Changed(generation, close_editor, result))
            },
        )
    }

    pub(super) fn update_game_launch(&mut self, edit: GameLaunchEdit) -> Task<Message> {
        let Some(draft) = self.draft.as_mut() else {
            return Task::none();
        };
        match edit {
            GameLaunchEdit::WineRuntime(id) if cfg!(unix) => draft.launch_setup.wine_runtime = id,
            GameLaunchEdit::WineRuntime(_) => {}
            GameLaunchEdit::CustomLauncher(path) => draft.launch_setup.custom_launcher = path,
            GameLaunchEdit::CustomLauncherEnabled(enabled) => {
                draft.launch_setup.custom_launcher_enabled = enabled;
            }
        }
        self.launch_save_message = None;
        Task::none()
    }
}
