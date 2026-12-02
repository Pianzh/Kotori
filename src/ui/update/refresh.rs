//! 导航和保存触发的本机读取。只接收最新一次请求的结果，保护仍在编辑的草稿。

use super::super::*;
use std::time::Instant;

#[derive(Debug, Default)]
pub(in crate::ui) struct RefreshState {
    observed_at: Option<Instant>,
    library_generation: u64,
    sync_generation: u64,
    pub(in crate::ui) view_generation: u64,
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
        self.library_generation = self.library_generation.wrapping_add(1);
        self.sync_generation = self.sync_generation.wrapping_add(1);
        self.wine_saving = false;
    }

    pub(super) fn finish_sync_read(
        &self,
        request: u64,
        activity: u64,
        current_activity: u64,
    ) -> bool {
        request == self.sync_generation && activity == current_activity
    }
}

impl App {
    pub(in crate::ui) fn reload_sync(&mut self) -> Task<Message> {
        self.refresh.sync_generation = self.refresh.sync_generation.wrapping_add(1);
        let request = self.refresh.sync_generation;
        let activity = self.activity_generation;
        let socket = self.daemon_socket.clone();
        Task::perform(
            async move { load_sync_status(&socket).await },
            move |result| Message::SyncStatusRead(request, activity, Box::new(result)),
        )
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

    pub(super) fn read_library(&mut self, show_activity: bool) -> Task<Message> {
        self.refresh.library_generation = self.refresh.library_generation.wrapping_add(1);
        let request = self.refresh.library_generation;
        let socket = self.daemon_socket.clone();
        let read = async move { load_games_from(&socket).await };
        let loaded = move |result| Message::LibraryRead(request, result);
        if show_activity {
            self.activity("重新载入游戏库", read, loaded)
        } else {
            Task::perform(read, loaded)
        }
    }

    pub(super) fn library_read(
        &mut self,
        request: u64,
        result: Result<Vec<UiGame>, String>,
    ) -> Task<Message> {
        if request != self.refresh.library_generation || self.daemon_paused {
            return Task::none();
        }
        self.update(Message::GamesLoaded(result))
    }

    pub(super) fn apply_library(&mut self, games: Vec<UiGame>) {
        if self.refresh.detail_baseline.is_none() {
            self.refresh.detail_baseline = self.selected_game().cloned();
        }
        self.games = games;
        self.reconcile_detail();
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
        if self.save_in_flight.is_some()
            || self.pending_save.is_some()
            || self.saving
            || self.picking
            || self.versions.busy
            || self.sync_form.busy
            || self.draft.as_ref().is_some_and(|draft| {
                draft.game_dir != draft.game_dir_original
                    || draft.exe != draft.exe_original
                    || draft.path_group_changed()
                    || draft.save_paths_changed()
                    || draft.launch_setup != draft.launch_setup_original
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
                && fresh.launch_setup == draft.launch_setup
            {
                draft.root_save_editor = fresh.root_save_editor;
                return;
            }
        }
        self.refresh.auto_baseline = Some(fresh.clone());
        self.draft = Some(fresh);
        self.refresh.detail_seed = self.refresh.detail_seed.wrapping_add(1);
    }
}
