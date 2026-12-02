//! GUI 打开时只提交一次后台同步，详情只提交当前游戏的优先请求。

use super::super::*;

pub(super) async fn load_detail_sync_row(socket: &Path, id: &str) -> Result<SyncGameRow, String> {
    let params = crate::rpc::params([("id", Value::String(id.to_owned()))]);
    let value = crate::rpc::call(socket, "sync.game_status", Some(params)).await?;
    if value["id"].as_str() != Some(id) {
        return Err("守护进程未返回当前游戏的同步状态".to_string());
    }
    Ok(parse_sync_game_row(&value))
}

pub(super) fn handles(message: &Message) -> bool {
    matches!(
        message,
        Message::BackgroundAutoSyncToggled(_)
            | Message::BackgroundAutoSyncSaved(_)
            | Message::BackgroundSyncRequested(_)
            | Message::DetailSyncLoaded(..)
    )
}

impl App {
    pub(super) fn observe_background_status(
        &mut self,
        requested_at: Option<std::time::Instant>,
        enabled: Option<bool>,
        status: BackgroundSyncStatus,
    ) -> bool {
        // 保存或后发的轮询已确认新状态；丢掉仍在途的旧回复。
        if requested_at <= self.background_setting_observed_at {
            return false;
        }
        self.background_setting_observed_at = requested_at;
        if !self.background_setting_pending {
            self.background_auto_sync = enabled;
        }
        let finished = !status.running
            && (self.background_sync_status.running
                || self.background_sync_status.revision != status.revision);
        self.background_sync_status = status;
        finished
    }

    pub(super) fn start_background_sync_once(&mut self) -> Task<Message> {
        if self.background_start_sent
            || self.daemon_paused
            || self.daemon_startup != daemon_startup::StartupState::Ready
        {
            return Task::none();
        }
        self.background_start_sent = true;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                daemon_startup::compatible_call(
                    &socket,
                    "sync.background_start",
                    None,
                    "后台服务尚未完成协议握手",
                )
                .await
                .map(|_| ())
            },
            Message::BackgroundSyncRequested,
        )
    }

    pub(super) fn focus_background_sync(&self, game_id: String) -> Task<Message> {
        if self.background_auto_sync == Some(false)
            || self.daemon_connected != Some(true)
            || self.daemon_startup != daemon_startup::StartupState::Ready
            || self.daemon_paused
            || self.background_setting_pending
        {
            return Task::none();
        }
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move {
                let params = crate::rpc::params([("id", Value::String(game_id))]);
                crate::rpc::call(&socket, "sync.background_focus", Some(params))
                    .await
                    .map(|_| ())
            },
            Message::BackgroundSyncRequested,
        )
    }

    pub(super) fn load_detail_sync(&self, id: String) -> Task<Message> {
        let socket = self.daemon_socket.clone();
        let generation = self.refresh.view_generation;
        Task::perform(
            async move {
                let result = load_detail_sync_row(&socket, &id).await;
                (id, result)
            },
            move |(id, result)| Message::DetailSyncLoaded(generation, id, result),
        )
    }

    pub(super) fn update_background_sync(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::BackgroundAutoSyncToggled(enabled) => {
                if self.background_setting_pending
                    || self.background_auto_sync.is_none()
                    || self.daemon_paused
                    || self.daemon_connected != Some(true)
                {
                    return Task::none();
                }
                self.background_setting_pending = true;
                self.background_setting_error = None;
                let socket = self.daemon_socket.clone();
                Task::perform(
                    async move {
                        let params = background_auto_sync_patch(enabled);
                        let reply =
                            crate::rpc::call(&socket, "sync.set_settings", Some(params)).await?;
                        reply["settings"]["background_auto_sync"]
                            .as_bool()
                            .ok_or_else(|| "守护进程未确认自动后台同步设置".to_string())
                    },
                    Message::BackgroundAutoSyncSaved,
                )
            }
            Message::BackgroundAutoSyncSaved(result) => {
                self.background_setting_pending = false;
                match result {
                    Ok(enabled) => {
                        self.background_auto_sync = Some(enabled);
                        self.background_setting_observed_at = Some(std::time::Instant::now());
                    }
                    Err(error) => {
                        self.background_setting_error =
                            Some(format!("保存自动后台同步设置失败：{error}"))
                    }
                }
                Task::none()
            }
            Message::BackgroundSyncRequested(result) => match result {
                Ok(()) => Task::none(),
                Err(error) => self.set_error(format!("后台同步请求失败：{error}")),
            },
            Message::DetailSyncLoaded(generation, id, result) => {
                if generation == self.refresh.view_generation
                    && self.selected.as_deref() == Some(id.as_str())
                {
                    self.detail_sync_row = Some(result);
                }
                Task::none()
            }
            _ => unreachable!("不是后台同步消息"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_requests_background_sync_only_after_a_successful_connection() {
        let (mut app, _) = App::new();
        app.update(Message::GamesLoaded(Err("未连接".into())));
        assert!(!app.background_start_sent);
        assert_eq!(
            app.update(Message::DaemonStartupFinished(Ok(
                daemon_startup::StartupOutcome::Ready(vec![])
            )))
            .into_effects()
            .len(),
            3,
            "握手后才提交后台请求、轻量状态和 Wine 查询"
        );
        assert!(
            app.update(Message::GamesLoaded(Ok(vec![])))
                .into_effects()
                .is_empty()
        );
        assert!(
            app.update(Message::StatusLoaded(Ok(DaemonStatus {
                protocol_revision: Some(crate::rpc::PROTOCOL_REVISION),
                ..Default::default()
            })))
            .into_effects()
            .is_empty()
        );
    }

    #[test]
    fn turning_off_background_sync_suppresses_focus_and_preserves_other_settings_edits() {
        let (mut app, _) = App::new();
        app.daemon_connected = Some(true);
        app.background_auto_sync = Some(true);
        app.update(Message::SyncField(SyncField::Bucket, "draft".into()));
        let task = app.update(Message::BackgroundAutoSyncToggled(false));
        assert_eq!(task.into_effects().len(), 1);
        assert_eq!(app.background_auto_sync, Some(true));
        assert!(
            app.focus_background_sync("demo".into())
                .into_effects()
                .is_empty()
        );
        app.update(Message::BackgroundAutoSyncSaved(Ok(false)));
        let stale = crate::ui::tasks::DaemonStatus {
            sessions: Default::default(),
            config: Default::default(),
            requested_at: app
                .background_setting_observed_at
                .map(|at| at - std::time::Duration::from_millis(1)),
            background_auto_sync: Some(true),
            background_sync: Default::default(),
            protocol_revision: Some(crate::rpc::PROTOCOL_REVISION),
            ..Default::default()
        };
        app.update(Message::StatusLoaded(Ok(stale)));
        assert_eq!(app.background_auto_sync, Some(false));
        assert!(
            app.focus_background_sync("demo".into())
                .into_effects()
                .is_empty()
        );
        assert!(app.sync_form.settings_dirty());
        assert_eq!(app.sync_form.bucket, "draft");

        app.games.push(crate::ui::test_support::ui_game());
        assert_eq!(
            app.update(Message::ToggleRun("demo".into()))
                .into_effects()
                .len(),
            1
        );
        assert_eq!(
            app.update(Message::SyncNow(Some("demo".into())))
                .into_effects()
                .len(),
            1
        );
    }

    #[test]
    fn selecting_a_game_adds_focus_only_when_background_sync_is_enabled() {
        let (mut app, _) = App::new();
        app.daemon_connected = Some(true);
        app.daemon_startup = daemon_startup::StartupState::Ready;
        app.games.push(crate::ui::test_support::ui_game());
        app.background_auto_sync = Some(false);
        let closed = app.update(Message::GameSelected("demo".into()));
        assert_eq!(closed.into_effects().len(), 2, "仅查询快照和单款状态");
        app.update(Message::BackToList);
        app.sync_banner = SyncBanner::default();
        app.background_auto_sync = Some(true);
        let open = app.update(Message::GameSelected("demo".into()));
        assert_eq!(open.into_effects().len(), 3, "增加单款优先请求");
    }

    #[test]
    fn reports_conflicts_and_failures_in_one_notice_after_the_scan() {
        let mut status: BackgroundSyncStatus = serde_json::from_value(serde_json::json!({
            "running": true,
            "issues": [
                { "id": "demo", "name": "Demo", "kind": "conflict", "detail": "冲突" },
                { "id": "other", "name": "Other", "kind": "failed", "detail": "索引不可用" }
            ]
        }))
        .unwrap();
        assert!(status.summary().is_empty());
        status.running = false;
        assert!(status.summary().contains("1 款存档有冲突，另有 1 款未同步"));
    }
}
