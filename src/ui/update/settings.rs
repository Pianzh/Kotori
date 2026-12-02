//! 服务启停、wine 设置、单游戏存档位置、环境检查那一块的消息。
//!
//! 从 `update/mod.rs` 拆出来。语义一字未动。

use super::super::*;

mod gamescope;

/// 这一族消息归 [`App::update_settings`] 接。
///
/// 分派表里那一长串变体清单搬到这里，是因为**它和 handler 是一家**：新增一条设置类的
/// 消息时两个地方挨着改，不容易漏，而 `update/mod.rs` 那边只剩一行。
///
/// ⚠ 漏了的后果是掉到 `update/mod.rs` 末尾那句 `unreachable!` 上（界面一按就 panic，
/// 整页渲染测试也会立刻炸）。
pub(super) fn is_settings_message(message: &Message) -> bool {
    matches!(
        message,
        Message::ServiceStart
            | Message::ServiceStop
            | Message::ServiceStopped(..)
            | Message::WineStatusLoaded(..)
            | Message::WinePrefixChanged(..)
            | Message::SaveWinePrefix
            | Message::ClearWinePrefix
            | Message::WinePrefixSaved(..)
            | Message::GamescopePathChanged(..)
            | Message::SetGamescopePath(..)
            | Message::GamescopePathLoaded(..)
            | Message::GamescopePathSaved(..)
            | Message::GameDirChanged(..)
            | Message::GameDirDiskChanged(..)
            | Message::GameDirRelativeChanged(..)
            | Message::ExeDiskChanged(..)
            | Message::ExeRelativeChanged(..)
            | Message::MountInferred(..)
            | Message::DirectLaunchToggled(..)
            | Message::AutoWatchToggled(..)
            | Message::ProcessNameChanged(..)
            | Message::SavePathKindChanged(..)
            | Message::SavePathChanged(..)
            | Message::SavePathExcludeChanged(..)
            | Message::AddSavePath
            | Message::RemoveSavePath(..)
            | Message::Tick
            | Message::StatusLoaded(..)
            | Message::ConfigSourcePicked(..)
            | Message::ConfigSourceSwitched(..)
            | Message::EnvironmentReload
            | Message::EnvironmentLoaded(..)
    )
}

impl App {
    pub(in crate::ui) fn load_tab_data(&mut self) -> Task<Message> {
        if self.daemon_startup != daemon_startup::StartupState::Ready {
            return Task::none();
        }
        match self.tab {
            Tab::Cloud => self.cloud_entered(),
            Tab::Settings | Tab::Sync => {
                let wine =
                    self.activity("探测 wine", load_wine_status(), Message::WineStatusLoaded);
                if self.tab == Tab::Settings {
                    Task::batch([wine, self.load_gamescope_path(), self.reload_environment()])
                } else {
                    Task::batch([wine, self.reload_sync()])
                }
            }
            _ => Task::none(),
        }
    }

    fn reload_environment(&mut self) -> Task<Message> {
        self.environment_generation += 1;
        let generation = self.environment_generation;
        let socket = self.daemon_socket.clone();
        self.activity(
            "检查运行环境",
            async move { load_environment(&socket).await },
            move |result| Message::EnvironmentLoaded(generation, result),
        )
    }

    /// 会话轮询的那一拍:问一次状态,并挂上下一拍。
    ///
    /// 单独成函数是有理由的:`Tick` 是"只能由自身续期"的链,后台任务 panic 时那一拍会
    /// 被整条丢掉 —— [`Message::EffectPanicked`] 负责把同一拍重新接上(见 `driver::spawn`)。
    pub(super) fn poll_status(&mut self) -> Task<Message> {
        let socket = self.daemon_socket.clone();
        let poll = Task::perform(
            async move { load_status(&socket).await },
            Message::StatusLoaded,
        );
        let next = Task::perform(async { tokio::time::sleep(STATUS_POLL).await }, |_| {
            Message::Tick
        });
        let poll = match self.daemon_startup {
            daemon_startup::StartupState::Pending | daemon_startup::StartupState::Deferred
                if !self.daemon_paused =>
            {
                self.begin_daemon_startup()
            }
            daemon_startup::StartupState::Checking if !self.daemon_paused => Task::none(),
            _ => poll,
        };
        Task::batch([poll, next])
    }

    /// update_settings 负责的那一批消息。
    ///
    /// 拆出来只是因为 `update` 那个 match 太长：**这里改的仍然是同一个 `App`**，
    /// 语义一字未动。
    pub(super) fn update_settings(&mut self, message: Message) -> Task<Message> {
        match message {
            // ── 后台服务(守护进程)的启停 ────────────────────────────────────
            Message::ServiceStart => {
                if self.service_busy {
                    return Task::none();
                }
                self.background_start_sent = false;
                self.set_daemon_paused(false);
                self.service_busy = true;
                self.service_msg = None;
                self.begin_daemon_startup()
            }
            Message::ServiceStop => {
                // 先立旗再发请求:回包还没回来时那次会话轮询就可能已经在路上了。
                self.set_daemon_paused(true);
                self.service_busy = true;
                self.service_msg = None;
                if self.daemon_startup == daemon_startup::StartupState::Checking {
                    return Task::none();
                }
                self.send_manual_stop(false)
            }
            Message::ServiceStopped(result) => {
                self.service_busy = false;
                match result {
                    Ok(message) => {
                        self.daemon_startup = daemon_startup::StartupState::Pending;
                        self.daemon_stopped_at = Some(std::time::Instant::now());
                        self.background_start_sent = false;
                        self.daemon_connected = Some(false);
                        // 会话列表随之作废:守护进程走了,这里再也问不到谁在跑。
                        self.running.clear();
                        self.background_sync_status = BackgroundSyncStatus::default();
                        self.service_msg = Some(FormMsg::ok(format!(
                            "{message}（正在玩的游戏不受影响,但它退出后不会再自动上传存档）"
                        )));
                    }
                    Err(e) => {
                        // 没停掉就别立那块牌子,否则界面在说一件没发生的事。
                        self.set_daemon_paused(false);
                        self.service_msg = Some(FormMsg::error(format!("停止失败: {e}")));
                    }
                }
                Task::none()
            }
            Message::WineStatusLoaded(result) => {
                let mut error_task = Task::none();
                match result {
                    Ok(status) => {
                        // Do not clobber an edit that is still in progress: this
                        // reply can arrive a second after the user started typing.
                        if !self.wine_prefix_dirty && !self.refresh.wine_saving {
                            self.wine_prefix_input = status.configured.clone().unwrap_or_default();
                        }
                        self.wine_status = Some(status);
                    }
                    Err(e) => error_task = self.set_error(e),
                }
                error_task
            }
            Message::WinePrefixChanged(value) => {
                self.wine_prefix_input = value;
                self.wine_prefix_dirty = true;
                Task::none()
            }
            Message::SaveWinePrefix => {
                if self.refresh.wine_saving {
                    return Task::none();
                }
                self.refresh.wine_saving = true;
                self.refresh
                    .wine_saving_input
                    .clone_from(&self.wine_prefix_input);
                let prefix = self.wine_prefix_input.trim().to_string();
                self.wine_msg = None;
                let socket = self.daemon_socket.clone();
                self.activity(
                    "保存 wine 前缀",
                    async move { set_wine_prefix(&socket, Some(prefix)).await },
                    Message::WinePrefixSaved,
                )
            }
            Message::ClearWinePrefix => {
                if self.refresh.wine_saving {
                    return Task::none();
                }
                self.refresh.wine_saving = true;
                self.refresh
                    .wine_saving_input
                    .clone_from(&self.wine_prefix_input);
                self.wine_msg = None;
                let socket = self.daemon_socket.clone();
                self.activity(
                    "清除 wine 前缀",
                    async move { set_wine_prefix(&socket, None).await },
                    Message::WinePrefixSaved,
                )
            }
            Message::WinePrefixSaved(result) => {
                self.refresh.wine_saving = false;
                self.refresh.wine_saved_at = Some(std::time::Instant::now());
                self.wine_msg = Some(match &result {
                    Ok(()) => "已保存".to_string(),
                    Err(e) => format!("保存失败: {e}"),
                });
                if result.is_ok() && self.wine_prefix_input == self.refresh.wine_saving_input {
                    // The daemon holds it now, so a reload may refill the field.
                    self.wine_prefix_dirty = false;
                }
                let error_task = match &result {
                    Err(e) => self.set_error(e.clone()),
                    Ok(()) => Task::none(),
                };
                Task::batch([
                    error_task,
                    self.activity(
                        "探测 wine",
                        async { load_wine_status().await },
                        Message::WineStatusLoaded,
                    ),
                ])
            }
            m @ (Message::GamescopePathChanged(..)
            | Message::SetGamescopePath(..)
            | Message::GamescopePathLoaded(..)
            | Message::GamescopePathSaved(..)) => self.update_gamescope_path(m),
            Message::DirectLaunchToggled(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.direct_launch = value;
                }
                self.schedule_auto_save()
            }
            // 自动追踪与启动方式**不互斥**(用户 2026-09-20):它只说"不是 kotori
            // 启动的那一局也要跟",开着它照样能从上面点启动。
            Message::AutoWatchToggled(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.auto_watch = value;
                }
                self.schedule_auto_save()
            }
            Message::ProcessNameChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.process_name = value;
                }
                self.schedule_auto_save()
            }
            // ⚠ 「路径」这一组**不排自动保存**（用户 2026-09-25 改的主意）：它归页面上
            // 那颗「保存路径」按钮。改路径时顺手把旧的外置盘引用清掉 —— 它已经不再指向
            // 这条路径了；想留着就自己重填，或者在盘上让 daemon 保存时重新识别一次。
            Message::GameDirChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.game_dir = value;
                    draft.game_dir_mount = MountRef::default();
                }
                Task::none()
            }
            Message::GameDirDiskChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.game_dir_mount.disk = value;
                }
                Task::none()
            }
            Message::GameDirRelativeChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.game_dir_mount.relative = value;
                }
                Task::none()
            }
            Message::ExeDiskChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.exe_mount.disk = value;
                }
                Task::none()
            }
            Message::ExeRelativeChanged(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.exe_mount.relative = value;
                }
                Task::none()
            }
            // 挑完路径之后认出来的盘引用：写进草稿那两栏，按钮随之亮起（按了才落盘）。
            Message::MountInferred(for_exe, result) => {
                if let Ok(Some(mount)) = result
                    && let Some(draft) = &mut self.draft
                {
                    if for_exe {
                        draft.exe_mount = mount;
                    } else {
                        draft.game_dir_mount = mount;
                    }
                }
                Task::none()
            }
            // ⚠ 存档位置与路径同一条规矩：这里只改草稿，落盘归那颗按钮。
            Message::SavePathKindChanged(index, kind) => {
                if let Some(entry) = self
                    .draft
                    .as_mut()
                    .and_then(|d| d.save_paths.get_mut(index))
                    .filter(|entry| entry.kind != "root_whitelist")
                {
                    entry.kind = kind;
                }
                Task::none()
            }
            Message::SavePathChanged(index, value) => {
                if let Some(draft) = self.draft.as_mut()
                    && let Some(entry) = draft.save_paths.get_mut(index)
                    && entry.kind != "root_whitelist"
                {
                    entry.path = value.clone();
                    // 手动敲的路径也自动认 kind(用户 2026-09-19),优先级与「浏览…」
                    // 相同:相对 → 令牌 → 绝对。认不出(输入到一半)就保持原样;
                    // 改写后的令牌写法只进档案,不打断正在输入的那个框(它的文本
                    // 是页面自持的,render 只同步 kind,见 `render/detail.rs`)。
                    let game_dir = std::path::PathBuf::from(draft.game_dir.trim());
                    if let Some((kind, rewritten)) = crate::wine::infer_save_path(&game_dir, &value)
                    {
                        entry.kind = kind.as_str().to_string();
                        entry.path = rewritten;
                    }
                }
                Task::none()
            }
            Message::SavePathExcludeChanged(index, value) => {
                if let Some(entry) = self
                    .draft
                    .as_mut()
                    .and_then(|d| d.save_paths.get_mut(index))
                    .filter(|entry| entry.kind != "root_whitelist")
                {
                    entry.exclude = value;
                }
                Task::none()
            }
            Message::AddSavePath => {
                if let Some(draft) = &mut self.draft
                    && crate::ui::root_saves::root_entry(&draft.save_paths).is_none()
                {
                    // 默认给相对写法:它是推荐顺序的第一位(用户 2026-09-19),
                    // 输入路径后 kind 还会自动跟着文本走。
                    draft.save_paths.push(SavePathDraft {
                        kind: "relative".to_string(),
                        path: "savedata".to_string(),
                        exclude: String::new(),
                        rules: Vec::new(),
                    });
                }
                Task::none()
            }
            Message::RemoveSavePath(index) => {
                if let Some(draft) = &mut self.draft
                    && index < draft.save_paths.len()
                    && draft.save_paths[index].kind != "root_whitelist"
                {
                    draft.save_paths.remove(index);
                }
                Task::none()
            }
            Message::Tick => self.poll_status(),
            Message::StatusLoaded(Ok(status)) => {
                if self.daemon_paused
                    && (self.service_busy
                        || matches!((status.requested_at, self.daemon_stopped_at), (Some(requested), Some(stopped)) if requested <= stopped))
                {
                    return Task::none();
                }
                if !self.accept_status(status.requested_at) {
                    return Task::none();
                }
                if self.daemon_startup == daemon_startup::StartupState::Ready
                    && status.protocol_revision.unwrap_or_default() < crate::rpc::PROTOCOL_REVISION
                {
                    self.daemon_startup = daemon_startup::StartupState::Pending;
                    self.background_start_sent = false;
                }
                self.running = status.sessions;
                let background_finished = self.observe_background_status(
                    status.requested_at,
                    status.background_auto_sync,
                    status.background_sync,
                );
                // 配置落点跟着同一次回包刷新 —— 别处切过(CLI、另一台界面)这边也跟上。
                self.config_source = status.config;
                if !self.refresh.wine_saving
                    && status.requested_at > self.refresh.wine_saved_at
                    && let Some(prefix) = status.wine_prefix
                {
                    if !self.wine_prefix_dirty {
                        self.wine_prefix_input = prefix.clone().unwrap_or_default();
                    }
                    if let Some(wine) = &mut self.wine_status {
                        wine.configured = prefix;
                    }
                }
                if cfg!(unix)
                    && !self.gamescope.busy
                    && !self.gamescope.dirty
                    && status.requested_at > self.refresh.gamescope_saved_at
                    && let Some(path) = status.gamescope_path
                {
                    self.gamescope.input = path.unwrap_or_default();
                }
                self.daemon_connected = Some(true);
                // 会话轮询有回应就说明它活着 —— 哪怕是别处重新起的。这时"已停止"
                // 那块牌子必须摘掉,不然侧栏说"已连接"、设置页说过"已停止"。
                //
                // ⚠ 但有一次启停请求在途时**不能**摘:那段窗口里的状态回包是"停止请求
                // 发出之前"就发出去的,拿它撤销用户刚点的「停止服务」,界面会从"已停止"
                // 跳回"未运行",用户再点一次刷新就把守护进程又拉回来了(BUG-18)。
                if !self.service_busy {
                    let was_paused = self.daemon_paused;
                    self.set_daemon_paused(false);
                    if was_paused {
                        return self.begin_daemon_startup();
                    }
                }
                if self.daemon_startup != daemon_startup::StartupState::Ready {
                    return Task::none();
                }
                let start = self.start_background_sync_once();
                Task::batch([
                    start,
                    self.refresh_from_status(status.ui_revisions, background_finished),
                ])
            }
            Message::StatusLoaded(Err(e)) => {
                // Do not fight the reconnect loop for the error banner; just
                // mark the daemon as gone and let the user see it.
                self.daemon_connected = Some(false);
                if self.daemon_startup == daemon_startup::StartupState::Ready && !self.daemon_paused
                {
                    self.daemon_startup = daemon_startup::StartupState::Pending;
                    self.background_start_sent = false;
                }
                tracing::debug!("status poll failed: {e}");
                Task::none()
            }

            // ── 配置放在哪(便携 / 平台默认) ────────────────────────────────
            Message::ConfigSourcePicked(portable) => {
                if self.config_switching {
                    return Task::none();
                }
                self.config_switching = true;
                self.config_msg = None;
                let socket = self.daemon_socket.clone();
                self.activity(
                    "切换配置来源",
                    async move { set_config_source(&socket, portable).await },
                    Message::ConfigSourceSwitched,
                )
            }
            Message::ConfigSourceSwitched(result) => {
                self.config_switching = false;
                match result {
                    Ok(message) => {
                        self.config_msg = Some((message, true));
                        // 位置变了 ⇒ 重读一次状态,把新路径与按钮的可用性推回去。
                        let socket = self.daemon_socket.clone();
                        return Task::perform(
                            async move { load_status(&socket).await },
                            Message::StatusLoaded,
                        );
                    }
                    Err(e) => self.config_msg = Some((format!("切换失败: {e}"), false)),
                }
                Task::none()
            }
            Message::EnvironmentReload => {
                Task::batch([self.load_gamescope_path(), self.reload_environment()])
            }
            Message::EnvironmentLoaded(generation, result) => {
                if generation == self.environment_generation {
                    match result {
                        Ok(environment) => self.environment = Some(environment),
                        // 问不到就保留上一份报告。
                        Err(error) => tracing::debug!("environment report failed: {error}"),
                    }
                }
                Task::none()
            }
            // 委派是按变体名精确列的：漏一个就会走到这里，测试会立刻炸。
            other => unreachable!("update_settings 收到了不该由它处理的消息: {other:?}"),
        }
    }
}
