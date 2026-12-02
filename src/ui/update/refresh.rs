//! 复用状态轮询的版本戳，按需刷新游戏库和当前页面。自动刷新只读本地状态。

use super::super::*;
use super::background_sync::load_detail_sync_row;
use std::time::Instant;

#[derive(Debug, Default)]
pub(in crate::ui) struct RefreshState {
    observed_at: Option<Instant>,
    revisions: Option<UiRevisions>,
    library_stamp: Option<(String, u64, u64)>,
    library_pending: Option<(u64, bool)>,
    library_generation: u64,
    visible_stamp: Option<VisibleStamp>,
    visible_pending: Option<u64>,
    visible_generation: u64,
    sync_generation: u64,
    sync_pending: Option<u64>,
    pub(super) view_generation: u64,
    detail_status_revision: u64,
    manual: u64,
    manual_status_pending: bool,
    pub(in crate::ui) detail_baseline: Option<UiGame>,
    pub(in crate::ui) auto_baseline: Option<Draft>,
    pub(in crate::ui) detail_seed: u64,
    pub(in crate::ui) wine_saving: bool,
    pub(in crate::ui) wine_saved_at: Option<Instant>,
    pub(in crate::ui) wine_saving_input: String,
    pub(in crate::ui) gamescope_saved_at: Option<Instant>,
}

#[cfg(test)]
mod tests;

impl RefreshState {
    pub(super) fn leave_detail(&mut self) {
        self.detail_baseline = None;
        self.auto_baseline = None;
        self.view_generation = self.view_generation.wrapping_add(1);
    }

    pub(super) fn clear_pending(&mut self) {
        self.library_pending = None;
        self.library_stamp = None;
        self.visible_pending = None;
        self.visible_stamp = None;
        self.sync_pending = None;
        self.manual_status_pending = false;
        self.wine_saving = false;
    }

    pub(super) fn finish_sync_read(
        &mut self,
        request: u64,
        activity: u64,
        current_activity: u64,
    ) -> bool {
        if self.sync_pending != Some(request) {
            return false;
        }
        self.sync_pending = None;
        activity == current_activity
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VisibleTarget {
    Detail(String),
    Sync,
    Settings,
    Cloud,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisibleStamp {
    target: VisibleTarget,
    revisions: Option<UiRevisions>,
    view_generation: u64,
    manual: u64,
    detail_status_revision: u64,
}

#[derive(Debug, Clone)]
enum VisibleData {
    Detail(Result<SyncGameRow, String>, Result<SyncSnapshot, String>),
    Sync(Result<SyncStatus, String>),
    Settings(Result<Environment, String>),
    Cloud(Result<CloudListReply, String>),
}

#[derive(Debug, Clone)]
pub struct VisibleRead {
    request: u64,
    activity: u64,
    stamp: VisibleStamp,
    data: VisibleData,
}

impl App {
    pub(in crate::ui) fn reload_sync(&mut self) -> Task<Message> {
        self.refresh.sync_generation = self.refresh.sync_generation.wrapping_add(1);
        let request = self.refresh.sync_generation;
        self.refresh.sync_pending = Some(request);
        let activity = self.activity_generation;
        Task::perform(load_sync_status(), move |result| {
            Message::SyncStatusRead(request, activity, Box::new(result))
        })
    }

    pub(super) fn refresh_clicked(&mut self) -> Task<Message> {
        if self.loading || self.service_busy || self.refresh.manual_status_pending {
            return Task::none();
        }
        self.error = None;
        if self.daemon_paused {
            return self.read_library(true);
        }
        if self.daemon_startup != daemon_startup::StartupState::Ready {
            return self.begin_daemon_startup();
        }
        self.refresh.manual_status_pending = true;
        // 先取最新的版本戳；手动刷新不另起一条定时器链。
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move { load_status(&socket).await },
            Message::RefreshStatusLoaded,
        )
    }

    pub(super) fn manual_status_loaded(
        &mut self,
        result: Result<DaemonStatus, String>,
    ) -> Task<Message> {
        if !std::mem::take(&mut self.refresh.manual_status_pending) || self.daemon_paused {
            return Task::none();
        }
        match result {
            Ok(status) => {
                self.refresh.manual = self.refresh.manual.wrapping_add(1);
                if status.requested_at.is_some() && status.requested_at <= self.refresh.observed_at
                {
                    return self.refresh_from_status(self.refresh.revisions.clone(), false);
                }
                self.update(Message::StatusLoaded(Ok(status)))
            }
            Err(error) => Task::batch([
                self.update(Message::StatusLoaded(Err(error.clone()))),
                self.set_error(error),
            ]),
        }
    }

    pub(super) fn accept_status(&mut self, requested: Option<Instant>) -> bool {
        if requested.is_some() && requested <= self.refresh.observed_at {
            return false;
        }
        if requested.is_some() {
            self.refresh.observed_at = requested;
        }
        true
    }

    pub(super) fn refresh_from_status(
        &mut self,
        revisions: Option<UiRevisions>,
        background_finished: bool,
    ) -> Task<Message> {
        self.refresh.revisions = revisions;
        if background_finished && self.selected.is_some() {
            self.refresh.detail_status_revision =
                self.refresh.detail_status_revision.wrapping_add(1);
        }
        self.reconcile_detail();

        let stamp = self.library_stamp();
        let library = if stamp.is_some()
            && self.refresh.library_stamp != stamp
            && self.refresh.library_pending.is_none()
            && !self.game_save_pending()
        {
            self.read_library(false)
        } else {
            Task::none()
        };
        Task::batch([library, self.refresh_visible()])
    }

    fn library_stamp(&self) -> Option<(String, u64, u64)> {
        match &self.refresh.revisions {
            Some(revisions) => Some((
                revisions.instance.clone(),
                revisions.config,
                self.refresh.manual,
            )),
            None if self.refresh.manual != 0 => Some((String::new(), 0, self.refresh.manual)),
            None => None,
        }
    }

    pub(super) fn read_library(&mut self, explicit: bool) -> Task<Message> {
        self.refresh.library_generation = self.refresh.library_generation.wrapping_add(1);
        let request = self.refresh.library_generation;
        self.refresh.library_pending = Some((request, explicit));
        let socket = self.daemon_socket.clone();
        let read = async move { load_games_from(&socket).await };
        let loaded = move |result| Message::LibraryRead(request, result);
        if explicit {
            self.activity("重新载入游戏库", read, loaded)
        } else {
            self.refresh.library_stamp = self.library_stamp();
            Task::perform(read, loaded)
        }
    }

    pub(super) fn library_read(
        &mut self,
        request: u64,
        result: Result<Vec<UiGame>, String>,
    ) -> Task<Message> {
        let Some((active, explicit)) = self.refresh.library_pending else {
            return Task::none();
        };
        if request != active {
            return Task::none();
        }
        self.refresh.library_pending = None;
        if !explicit
            && (self.game_save_pending()
                || self.daemon_paused
                || self.daemon_startup != daemon_startup::StartupState::Ready)
        {
            self.refresh.library_stamp = None;
            return Task::none();
        }
        match result {
            Err(error) if !explicit => {
                tracing::debug!("自动刷新游戏库失败：{error}");
                self.refresh.library_stamp = None;
                Task::none()
            }
            result => Task::batch([
                self.update(Message::GamesLoaded(result)),
                self.refresh_visible(),
            ]),
        }
    }

    pub(super) fn apply_library(&mut self, games: Vec<UiGame>) {
        // 留住草稿所依据的游戏；外部删除时仍能显示正在编辑的那一页，库本身照常移除该行。
        if self.refresh.detail_baseline.is_none() {
            self.refresh.detail_baseline = self.selected_game().cloned();
        }
        self.games = games;
        self.reconcile_detail();
    }

    fn game_save_pending(&self) -> bool {
        self.save_in_flight.is_some() || self.pending_save.is_some() || self.saving
    }

    fn reconcile_detail(&mut self) {
        let (Some(id), Some(baseline)) = (&self.selected, &self.refresh.detail_baseline) else {
            return;
        };
        let game = self.games.iter().find(|game| game.id == *id);
        if game == Some(baseline) {
            self.refresh.detail_baseline = None;
            return;
        }
        if self.game_save_pending()
            || self.picking
            || self.versions.busy
            || self.sync_form.busy
            || self.draft.as_ref().is_some_and(|draft| {
                draft.game_dir != draft.game_dir_original
                    || draft.exe != draft.exe_original
                    || draft.path_group_changed()
                    || draft.save_paths_changed()
                    || draft.root_save_editor.conversion.is_some()
                    || !self.refresh.auto_baseline.as_ref().map_or_else(
                        || draft.auto_fields_match(&Draft::from_game(baseline)),
                        |stored| draft.auto_fields_match(stored),
                    )
            })
        {
            return;
        }
        let Some(game) = game else {
            self.selected = None;
            self.draft = None;
            self.saved_msg = None;
            self.confirm_delete = false;
            self.confirm_stop = false;
            self.versions.closed();
            self.detail_sync_row = None;
            self.sync_banner = SyncBanner::default();
            self.sync_restore_pending = None;
            self.refresh.leave_detail();
            return;
        };
        self.refresh.detail_baseline = None;
        let mut fresh = Draft::from_game(game);
        if let Some(draft) = &mut self.draft {
            if fresh.game_dir == draft.game_dir && fresh.save_paths == draft.save_paths {
                fresh.root_save_editor = std::mem::take(&mut draft.root_save_editor);
            }
            if fresh.auto_fields_match(draft)
                && fresh.exe == draft.exe
                && fresh.game_dir == draft.game_dir
                && fresh.save_paths == draft.save_paths
                && fresh.game_dir_mount == draft.game_dir_mount
                && fresh.exe_mount == draft.exe_mount
            {
                draft.root_save_editor = fresh.root_save_editor;
                return;
            }
        }
        self.refresh.auto_baseline = Some(fresh.clone());
        self.draft = Some(fresh);
        self.refresh.detail_seed = self.refresh.detail_seed.wrapping_add(1);
    }

    fn visible_target(&self) -> Option<VisibleTarget> {
        match self.tab {
            Tab::Games => self.selected.clone().map(VisibleTarget::Detail),
            Tab::Sync => Some(VisibleTarget::Sync),
            Tab::Settings => Some(VisibleTarget::Settings),
            Tab::Cloud => Some(VisibleTarget::Cloud),
            Tab::Add => None,
        }
    }

    fn visible_busy(&self, target: &VisibleTarget) -> bool {
        match target {
            VisibleTarget::Detail(id) => {
                self.refresh.library_pending.is_some()
                    || self.game_save_pending()
                    || self.sync_form.busy
                    || self.versions.busy
                    || self.sync_banner.loading
                    || !self.games.iter().any(|game| game.id == *id)
            }
            VisibleTarget::Sync => {
                self.sync_form.busy
                    || self.background_setting_pending
                    || self.refresh.sync_pending.is_some()
            }
            VisibleTarget::Cloud => {
                self.cloud.loading
                    || self.cloud.scanning
                    || self.cloud.busy
                    || self.cloud_version.busy
                    || self.cloud.versions_loading
                    || self.cloud.pending().is_some()
                    || self.cloud_version.pending().is_some()
            }
            VisibleTarget::Settings => self.refresh.wine_saving || self.config_switching,
        }
    }

    fn visible_stamp(&self, target: VisibleTarget) -> VisibleStamp {
        let mut revisions = self.refresh.revisions.clone();
        if let Some(revisions) = &mut revisions {
            if matches!(target, VisibleTarget::Cloud | VisibleTarget::Settings) {
                revisions.sync = 0;
            }
            if target == VisibleTarget::Settings {
                revisions.index = 0;
            }
        }
        VisibleStamp {
            detail_status_revision: if matches!(target, VisibleTarget::Detail(_)) {
                self.refresh.detail_status_revision
            } else {
                0
            },
            target,
            revisions,
            view_generation: self.refresh.view_generation,
            manual: self.refresh.manual,
        }
    }

    fn refresh_visible(&mut self) -> Task<Message> {
        if self.daemon_paused
            || self.daemon_startup != daemon_startup::StartupState::Ready
            || self.refresh.visible_pending.is_some()
            || (self.refresh.revisions.is_none() && self.refresh.manual == 0)
        {
            return Task::none();
        }
        let Some(target) = self.visible_target() else {
            return Task::none();
        };
        if self.visible_busy(&target) {
            return Task::none();
        }
        let stamp = self.visible_stamp(target);
        if self.refresh.visible_stamp.as_ref() == Some(&stamp) {
            return Task::none();
        }
        self.refresh.visible_generation = self.refresh.visible_generation.wrapping_add(1);
        let request = self.refresh.visible_generation;
        self.refresh.visible_pending = Some(request);
        let socket = self.daemon_socket.clone();
        let activity = self.activity_generation;
        Task::perform(
            async move {
                let data = match &stamp.target {
                    VisibleTarget::Detail(id) => {
                        let (row, snapshot) = tokio::join!(
                            load_detail_sync_row(&socket, id),
                            sync_snapshot(&socket, id)
                        );
                        VisibleData::Detail(row, snapshot)
                    }
                    VisibleTarget::Sync => VisibleData::Sync(load_sync_status().await),
                    VisibleTarget::Settings => {
                        VisibleData::Settings(load_environment(&socket).await)
                    }
                    VisibleTarget::Cloud => VisibleData::Cloud(
                        crate::rpc::call(&socket, "sync.cloud_cache", None)
                            .await
                            .and_then(|value| parse_cloud_list(&value)),
                    ),
                };
                VisibleRead {
                    request,
                    activity,
                    stamp,
                    data,
                }
            },
            |read| Message::VisibleRead(Box::new(read)),
        )
    }

    pub(super) fn visible_read(&mut self, read: VisibleRead) -> Task<Message> {
        if self.refresh.visible_pending != Some(read.request) {
            return Task::none();
        }
        self.refresh.visible_pending = None;
        if self.daemon_paused
            || self.daemon_startup != daemon_startup::StartupState::Ready
            || self
                .visible_target()
                .is_none_or(|target| self.visible_stamp(target) != read.stamp)
            || read.activity != self.activity_generation
            || self.visible_busy(&read.stamp.target)
        {
            return self.refresh_visible();
        }
        let target = &read.stamp.target;
        match read.data {
            VisibleData::Detail(row, snapshot) => {
                if let Ok(row) = row {
                    self.detail_sync_row = Some(Ok(row));
                }
                if let (VisibleTarget::Detail(id), Ok(snapshot)) = (target, snapshot) {
                    self.sync_banner.game_id.clone_from(id);
                    self.sync_banner.loaded(snapshot);
                }
            }
            VisibleData::Sync(Ok(status)) => {
                let confirm = self.sync_form.confirm_master_delete;
                self.sync_form.apply(&status, &status.settings);
                self.sync_form.confirm_master_delete = confirm;
                self.sync_status = Some(status);
            }
            VisibleData::Settings(Ok(environment)) => self.environment = Some(environment),
            VisibleData::Cloud(Ok(reply)) => self.apply_cached_cloud(reply),
            _ => {} // 只读刷新失败时保留上次显示；下次版本变化或手动刷新可重试。
        }
        self.refresh.visible_stamp = Some(read.stamp);
        self.refresh_visible()
    }
}
