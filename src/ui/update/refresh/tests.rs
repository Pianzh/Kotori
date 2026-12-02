use super::*;
use crate::ui::test_support::{sync_status_fixture, ui_game};

fn ready_app() -> App {
    let (mut app, _) = App::new();
    app.daemon_startup = daemon_startup::StartupState::Ready;
    app.daemon_connected = Some(true);
    app.background_start_sent = true;
    app.background_auto_sync = Some(false);
    app.games = vec![ui_game()];
    app
}

#[test]
fn entering_the_library_reads_once_and_discards_an_older_reply() {
    let mut app = ready_app();
    app.update(Message::TabChanged(Tab::Add));
    assert_eq!(
        app.update(Message::TabChanged(Tab::Games))
            .into_effects()
            .len(),
        2
    ); // 状态 + 游戏库
    let old_request = app.refresh.library_generation;
    assert!(
        app.update(Message::TabChanged(Tab::Games))
            .into_effects()
            .is_empty()
    );
    app.update(Message::TabChanged(Tab::Add));
    app.update(Message::TabChanged(Tab::Games));
    let latest = app.refresh.library_generation;
    assert_ne!(latest, old_request);
    app.library_read(
        latest,
        Ok(vec![UiGame {
            id: "new".into(),
            ..ui_game()
        }]),
    );
    app.library_read(old_request, Ok(vec![ui_game()]));
    assert_eq!(app.games[0].id, "new");
}

#[test]
fn selected_game_adopts_external_changes_only_after_the_local_draft_is_clean() {
    let mut app = ready_app();
    app.update(Message::GameSelected("demo".into()));
    let mut external = ui_game();
    external.exe = "/games/demo/theirs.exe".into();
    app.update(Message::ExePathChanged("/games/demo/mine.exe".into()));
    app.apply_library(vec![external.clone()]);
    assert_eq!(app.draft.as_ref().unwrap().exe, "/games/demo/mine.exe");
    assert_eq!(app.games[0].exe, external.exe);
    assert_eq!(app.refresh.detail_seed, 0);

    app.update(Message::ExePathChanged(ui_game().exe));
    app.reconcile_detail();
    assert_eq!(app.draft.as_ref().unwrap().exe, external.exe);
    assert_eq!(app.refresh.detail_seed, 1);

    app.apply_library(vec![]);
    assert!(app.selected.is_none());
    assert!(app.draft.is_none());
}

#[test]
fn deleting_a_game_elsewhere_does_not_discard_unsaved_input_or_inflight_save() {
    let mut app = ready_app();
    app.update(Message::GameSelected("demo".into()));
    app.update(Message::InternalWChanged("not yet a number".into()));
    app.update(Message::AutoSave(app.autosave_generation));
    let saved = app.save_in_flight.clone().unwrap();

    app.apply_library(vec![]);
    assert!(app.games.is_empty());
    assert_eq!(app.selected_game().unwrap().id, "demo");
    assert_eq!(app.draft.as_ref().unwrap().internal_w, "not yet a number");
    assert_eq!(
        app.save_in_flight.as_ref().unwrap().draft.internal_w,
        saved.draft.internal_w
    );

    app.update(Message::ProfileSaved(
        app.autosave_generation,
        Err("游戏已删除".into()),
    ));
    app.reconcile_detail();
    assert_eq!(app.draft.as_ref().unwrap().internal_w, "not yet a number");
    app.update(Message::BackToList);
    assert!(app.selected_game().is_none());
}

#[test]
fn sync_refresh_preserves_draft_and_credentials_and_drops_pre_save_reply() {
    let mut app = ready_app();
    app.update(Message::SyncField(SyncField::Bucket, "draft".into()));
    app.sync_form.master_password = "typing".into();
    app.sync_form.confirm_master_delete = true;
    app.update(Message::TabChanged(Tab::Sync));
    app.update(Message::SyncStatusRead(
        app.refresh.sync_generation,
        app.activity_generation,
        Box::new(Ok(sync_status_fixture())),
    ));
    assert!(app.sync_status.is_some());
    assert_eq!(app.sync_form.bucket, "draft");
    assert_eq!(app.sync_form.master_password, "typing");
    assert!(app.sync_form.confirm_master_delete);

    app.update(Message::TabChanged(Tab::Add));
    app.update(Message::TabChanged(Tab::Sync));
    let active = app.refresh.sync_generation;
    let activity = app.activity_generation;
    app.update(Message::SyncToggleEnabled(true));
    app.update(Message::SyncStatusRead(
        active,
        activity,
        Box::new(Ok(sync_status_fixture())),
    ));
    assert!(app.sync_form.enabled);
    assert!(app.sync_form.busy);
    assert_eq!(app.sync_form.bucket, "draft");
}

#[test]
fn sync_edits_made_after_saving_are_still_dirty() {
    let mut app = ready_app();
    app.update(Message::SyncStatusLoaded(Box::new(Ok(
        sync_status_fixture(),
    ))));
    app.update(Message::SyncField(SyncField::Prefix, "first prefix".into()));
    app.update(Message::SyncField(SyncField::Bucket, "saved".into()));
    assert_eq!(
        app.update(Message::SyncSaveSettings).into_effects().len(),
        1
    );
    app.update(Message::SyncField(SyncField::Bucket, String::new()));
    app.update(Message::SyncSettingsSaved(Ok(())));

    let mut status = sync_status_fixture();
    status.settings["bucket"] = "saved".into();
    status.settings["prefix"] = "normalized-prefix".into();
    app.update(Message::SyncStatusLoaded(Box::new(Ok(status))));

    assert!(app.sync_form.settings_dirty());
    assert!(app.sync_form.bucket.is_empty());
    assert_eq!(app.sync_form.prefix, "normalized-prefix");
    let next = app.sync_form.begin_settings_save().unwrap();
    assert_eq!(Value::Object(next), serde_json::json!({"bucket": ""}));
}

#[test]
fn refreshing_a_prefix_draft_updates_bucket_and_switches_without_submitting_them() {
    let mut app = ready_app();
    let mut status = sync_status_fixture();
    status.settings["enabled"] = false.into();
    app.update(Message::SyncStatusLoaded(Box::new(Ok(status.clone()))));
    app.update(Message::SyncField(SyncField::Prefix, "a-draft".into()));

    status.settings["bucket"] = "b-bucket".into();
    status.settings["enabled"] = true.into();
    status.settings["engine"] = "kopia".into();
    app.update(Message::SyncStatusLoaded(Box::new(Ok(status))));

    assert_eq!(app.sync_form.prefix, "a-draft");
    assert_eq!(app.sync_form.bucket, "b-bucket");
    assert!(app.sync_form.enabled);
    assert_eq!(app.sync_form.engine, "kopia");
    let patch = app.sync_form.begin_settings_save().unwrap();
    assert_eq!(
        Value::Object(patch),
        serde_json::json!({"prefix": "a-draft"})
    );
}

#[test]
fn a_refresh_for_the_previous_game_cannot_update_the_new_selection() {
    let mut app = ready_app();
    app.games.push(UiGame {
        id: "other".into(),
        ..ui_game()
    });
    app.update(Message::GameSelected("demo".into()));
    let request = app.refresh.view_generation;

    app.update(Message::GameSelected("other".into()));
    app.update(Message::DetailSyncLoaded(
        request,
        "demo".into(),
        Ok(SyncGameRow {
            id: "demo".into(),
            ..Default::default()
        }),
    ));
    assert_eq!(app.selected.as_deref(), Some("other"));
    assert!(app.detail_sync_row.is_none());
    assert_eq!(app.sync_banner.game_id, "other");
}

#[cfg(unix)]
#[test]
fn gamescope_setting_follows_other_clients_until_edited_locally() {
    let mut app = ready_app();
    let first = Instant::now();
    let status = |at, path: &str| {
        Message::StatusLoaded(Ok(DaemonStatus {
            requested_at: Some(at),
            protocol_revision: Some(crate::rpc::PROTOCOL_REVISION),
            gamescope_path: Some(Some(path.to_owned())),
            ..Default::default()
        }))
    };
    app.update(status(first, "/from/daemon"));
    assert_eq!(app.gamescope.input, "/from/daemon");

    app.update(Message::GamescopePathChanged("/my/draft".into()));
    app.update(status(
        first + std::time::Duration::from_secs(1),
        "/from/another/gui",
    ));
    assert_eq!(app.gamescope.input, "/my/draft");
}
