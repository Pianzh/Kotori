use super::*;
use crate::rpc::params;

impl App {
    pub(super) fn leave_graphics(&mut self) {
        if self.graphics.busy {
            // 写入不能取消。切回时仍等它确认，避免第二笔写入反超第一笔。
            self.graphics.snapshot = GraphicsSnapshot::default();
            self.graphics.revealed = None;
        } else {
            self.graphics.clear();
        }
    }

    pub(super) fn update_graphics(&mut self, message: Message) -> Task<Message> {
        if let Message::GraphicsLoaded(generation, revealed, result) = message {
            if generation != self.graphics.generation {
                return Task::none();
            }
            self.graphics.loading = false;
            self.graphics.revealing = false;
            self.graphics.busy = false;
            if self.tab != Tab::Settings || self.daemon_paused {
                self.graphics.clear();
                return Task::none();
            }
            match result {
                Ok(snapshot) => {
                    self.graphics.snapshot = *snapshot;
                    self.graphics.revealed = revealed;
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
        let mut reveal = None;
        let (method, args) = match message {
            Message::GraphicsReload => ("launch.graphics", None),
            Message::GraphicsReveal(key) => {
                if key.is_empty() || self.graphics.revealed.as_ref() == Some(&key) {
                    self.graphics.hide_value();
                    if self.graphics.revealing {
                        self.graphics.generation = self.graphics.generation.wrapping_add(1);
                        self.graphics.revealing = false;
                        self.graphics.loading = false;
                    }
                    return Task::none();
                }
                let args = params([("reveal", key.clone().into())]);
                reveal = Some(key);
                ("launch.graphics", Some(args))
            }
            Message::GraphicsGpu(id) => ("launch.graphics_set", Some(params([("gpu", id.into())]))),
            Message::GraphicsVariable(name, mode, value) => (
                "launch.graphics_set",
                Some(params([
                    ("name", name.into()),
                    ("mode", mode.into()),
                    ("value", value.into()),
                ])),
            ),
            _ => unreachable!("unexpected graphics message"),
        };
        self.graphics.hide_value();
        self.graphics.revealing = reveal.is_some();
        self.graphics.busy = method == "launch.graphics_set";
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
            move |result| Message::GraphicsLoaded(generation, reveal, result),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsing_only_cancels_reads_that_would_reveal_a_value() {
        let (mut app, _) = App::new();
        app.tab = Tab::Settings;
        app.daemon_startup = daemon_startup::StartupState::Ready;
        app.update(Message::GraphicsReload);
        let read = app.graphics.generation;
        app.update(Message::GraphicsReveal(String::new()));
        assert_eq!(app.graphics.generation, read);
        assert!(app.graphics.loading);

        app.update(Message::GraphicsReveal("EXAMPLE".into()));
        let read = app.graphics.generation;
        app.update(Message::GraphicsReveal(String::new()));
        app.update(Message::GraphicsLoaded(
            read,
            Some("EXAMPLE".into()),
            Ok(Box::default()),
        ));
        assert!(app.graphics.revealed.is_none());
        assert!(!app.graphics.loading);
    }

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
        app.update(Message::GraphicsLoaded(old_read, None, Ok(Box::default())));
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
        app.update(Message::GraphicsLoaded(write, None, Ok(Box::new(snapshot))));
        assert_eq!(app.graphics.snapshot.gpu, "device");
        assert!(!app.graphics.busy);
    }

    #[test]
    fn a_revealed_value_cannot_return_after_leaving_settings() {
        let (mut app, _) = App::new();
        app.tab = Tab::Settings;
        app.daemon_startup = daemon_startup::StartupState::Ready;
        assert_eq!(
            app.update(Message::GraphicsReveal("EXAMPLE".into()))
                .into_effects()
                .len(),
            1
        );
        let generation = app.graphics.generation;
        app.update(Message::TabChanged(Tab::Games));
        let snapshot = serde_json::from_value(serde_json::json!({
            "devices": [], "gpu": "", "variables": [{"name":"EXAMPLE", "effective":"visible", "mode":"inherit", "sensitive": true}]
        })).unwrap();
        app.update(Message::GraphicsLoaded(
            generation,
            Some("EXAMPLE".into()),
            Ok(snapshot),
        ));
        assert!(app.graphics.snapshot.variables.is_empty());
        assert!(app.graphics.revealed.is_none());
    }
}
