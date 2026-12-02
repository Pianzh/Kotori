use super::*;
use crate::rpc::params;

impl App {
    pub(super) fn leave_graphics(&mut self) {
        if self.graphics.busy {
            // 写入不能取消。切回时仍等它确认，避免第二笔写入反超第一笔。
            self.graphics.snapshot = GraphicsSnapshot::default();
            self.graphics.loaded = false;
        } else {
            self.graphics.clear();
        }
    }

    pub(super) fn update_graphics(&mut self, message: Message) -> Task<Message> {
        if let Message::GraphicsLoaded(generation, result) = message {
            if generation != self.graphics.generation {
                return Task::none();
            }
            self.graphics.loading = false;
            self.graphics.busy = false;
            let saved_overrides = std::mem::take(&mut self.graphics.saving_overrides);
            if saved_overrides && result.is_ok() {
                self.graphics.overrides_saved = self.graphics.overrides_saved.wrapping_add(1);
            }
            if self.tab != Tab::Settings || self.daemon_paused {
                self.graphics.clear();
                return Task::none();
            }
            match result {
                Ok(snapshot) => {
                    self.graphics.snapshot = *snapshot;
                    self.graphics.loaded = true;
                    self.graphics.error = None;
                }
                Err(error) => self.graphics.error = Some(error),
            }
            return Task::none();
        }

        if self.tab != Tab::Settings
            || self.daemon_paused
            || self.graphics.busy
            || self.daemon_startup != daemon_startup::StartupState::Ready
        {
            return Task::none();
        }
        self.graphics.saving_overrides = matches!(message, Message::GraphicsOverrides(..));
        let args = match message {
            Message::GraphicsReload => None,
            Message::GraphicsGpu(id) => Some(params([("gpu", id.into())])),
            Message::GraphicsOverrides(baseline, draft) => Some(params([
                ("baseline", baseline.into()),
                ("draft", draft.into()),
            ])),
            _ => unreachable!("unexpected graphics message"),
        };
        self.graphics.busy = args.is_some();
        let method = if self.graphics.busy {
            "launch.graphics_text_set"
        } else {
            "launch.graphics_text"
        };
        self.graphics.loading = !self.graphics.busy;
        self.graphics.error = None;
        self.graphics.generation = self.graphics.generation.wrapping_add(1);
        let generation = self.graphics.generation;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                let reply = crate::rpc::call(&socket, method, args).await?;
                serde_json::from_value(reply)
                    .map_err(|_| "后台服务返回的图形环境格式不正确".to_owned())
            },
            move |result| Message::GraphicsLoaded(generation, result),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_survives_a_tab_switch_and_an_older_read_cannot_undo_it() {
        let (mut app, _) = App::new();
        app.tab = Tab::Settings;
        app.daemon_startup = daemon_startup::StartupState::Ready;
        app.update(Message::GraphicsReload);
        let old_read = app.graphics.generation;
        app.update(Message::GraphicsGpu("device".into()));
        let write = app.graphics.generation;
        app.update(Message::TabChanged(Tab::Add));
        app.update(Message::TabChanged(Tab::Settings));
        assert!(app.graphics.busy);
        app.update(Message::GraphicsLoaded(old_read, Ok(Box::default())));
        assert!(app.graphics.busy);
        assert!(
            app.update(Message::GraphicsGpu(String::new()))
                .into_effects()
                .is_empty()
        );
        let snapshot = GraphicsSnapshot {
            gpu: "device".into(),
            ..Default::default()
        };
        app.update(Message::GraphicsLoaded(write, Ok(Box::new(snapshot))));
        assert_eq!(app.graphics.snapshot.gpu, "device");
        assert!(!app.graphics.busy);
    }

    #[test]
    fn a_plaintext_snapshot_cannot_return_after_leaving_settings() {
        let (mut app, _) = App::new();
        app.tab = Tab::Settings;
        app.daemon_startup = daemon_startup::StartupState::Ready;
        assert_eq!(app.update(Message::GraphicsReload).into_effects().len(), 1);
        let generation = app.graphics.generation;
        app.update(Message::TabChanged(Tab::Games));
        let snapshot = Box::new(GraphicsSnapshot {
            environment: "EXAMPLE=visible".into(),
            ..Default::default()
        });
        app.update(Message::GraphicsLoaded(generation, Ok(snapshot)));
        assert!(app.graphics.snapshot.environment.is_empty());
    }
}
