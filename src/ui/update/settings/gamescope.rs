use super::*;

impl App {
    pub(super) fn load_gamescope_path(&mut self) -> Task<Message> {
        if !cfg!(unix) || self.gamescope.busy {
            return Task::none();
        }
        self.gamescope.busy = true;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                let value = crate::rpc::call(&socket, "gamescope.status", None).await?;
                read_path(&value)
            },
            Message::GamescopePathLoaded,
        )
    }

    pub(super) fn update_gamescope_path(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::GamescopePathChanged(input) => {
                self.gamescope.input = input;
                self.gamescope.dirty = true;
                self.gamescope.message = None;
            }
            Message::GamescopePathLoaded(result) => {
                self.gamescope.busy = false;
                match result {
                    Ok(path) if !self.gamescope.dirty => {
                        self.gamescope.input = path.unwrap_or_default();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.gamescope.message = Some(FormMsg::error(format!("读取失败：{error}")));
                    }
                }
            }
            Message::SetGamescopePath(automatic) => {
                if !cfg!(unix)
                    || self.gamescope.busy
                    || self.daemon_paused
                    || self.daemon_startup != daemon_startup::StartupState::Ready
                {
                    return Task::none();
                }
                self.gamescope.busy = true;
                self.gamescope.message = None;
                let input = self.gamescope.input.clone();
                let path = if automatic {
                    Value::Null
                } else {
                    Value::String(input.clone())
                };
                let socket = self.daemon_socket.clone();
                return self.activity(
                    "保存 gamescope 路径",
                    async move {
                        let value = crate::rpc::call(
                            &socket,
                            "gamescope.set_path",
                            Some(crate::rpc::params([("path", path)])),
                        )
                        .await?;
                        read_path(&value)
                    },
                    move |result| Message::GamescopePathSaved(input, result),
                );
            }
            Message::GamescopePathSaved(input, result) => {
                self.gamescope.busy = false;
                match result {
                    Ok(path) => {
                        self.refresh.gamescope_saved_at = Some(std::time::Instant::now());
                        let text = if path.is_some() {
                            "已保存，下次使用 gamescope 启动时生效。"
                        } else {
                            "已恢复自动查找，下次使用 gamescope 启动时生效。"
                        };
                        if self.gamescope.input == input {
                            self.gamescope.input = path.unwrap_or_default();
                            self.gamescope.dirty = false;
                        }
                        self.gamescope.message = Some(FormMsg::ok(text));
                        return self.reload_environment();
                    }
                    Err(error) => {
                        self.gamescope.message = Some(FormMsg::error(format!("保存失败：{error}")));
                    }
                }
            }
            other => unreachable!("不是 gamescope 路径消息: {other:?}"),
        }
        Task::none()
    }
}

fn read_path(value: &Value) -> Result<Option<String>, String> {
    match value.get("path") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(path)) => Ok(Some(path.clone())),
        _ => Err("守护进程没有返回 gamescope 路径".into()),
    }
}
