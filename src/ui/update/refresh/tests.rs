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

fn revisions(config: u64) -> UiRevisions {
    UiRevisions {
        instance: "daemon-a".into(),
        config,
        ..Default::default()
    }
}

#[test]
fn polling_reloads_only_changed_libraries_and_rejects_superseded_reads() {
    let mut app = ready_app();
    assert_eq!(
        app.refresh_from_status(Some(revisions(1)), false)
            .into_effects()
            .len(),
        1
    );
    let old_request = app.refresh.library_generation;
    assert!(
        app.refresh_from_status(Some(revisions(1)), false)
            .into_effects()
            .is_empty()
    );

    app.read_library(true);
    let latest = app.refresh.library_generation;
    app.library_read(
        latest,
        Ok(vec![UiGame {
            id: "new".into(),
            ..ui_game()
        }]),
    );
    app.library_read(old_request, Ok(vec![ui_game()]));
    assert_eq!(app.games[0].id, "new");
    assert!(
        app.refresh_from_status(Some(revisions(1)), false)
            .into_effects()
            .is_empty()
    );

    assert_eq!(
        app.refresh_from_status(Some(revisions(2)), false)
            .into_effects()
            .len(),
        1
    );
    let request = app.refresh.library_generation;
    app.library_read(request, Ok(vec![]));
    assert!(app.games.is_empty());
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
    app.tab = Tab::Sync;
    app.update(Message::SyncField(SyncField::Bucket, "draft".into()));
    app.sync_form.master_password = "typing".into();
    app.sync_form.confirm_master_delete = true;
    app.refresh.revisions = Some(revisions(0));
    app.refresh_visible();
    let active = app.refresh.visible_pending.unwrap();
    let stamp = || VisibleStamp {
        target: VisibleTarget::Sync,
        revisions: Some(revisions(0)),
        view_generation: 0,
        manual: 0,
        detail_status_revision: 0,
    };
    app.visible_read(VisibleRead {
        request: active,
        activity: app.activity_generation,
        stamp: stamp(),
        data: VisibleData::Sync(Ok(sync_status_fixture())),
    });
    assert!(app.sync_status.is_some());
    assert_eq!(app.sync_form.bucket, "draft");
    assert_eq!(app.sync_form.master_password, "typing");
    assert!(app.sync_form.confirm_master_delete);

    app.refresh.visible_stamp = None;
    app.refresh_visible();
    let active = app.refresh.visible_pending.unwrap();
    let activity = app.activity_generation;
    app.update(Message::SyncToggleEnabled(true));
    app.visible_read(VisibleRead {
        request: active,
        activity,
        stamp: stamp(),
        data: VisibleData::Sync(Ok(sync_status_fixture())),
    });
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
    app.refresh.revisions = Some(revisions(0));
    app.update(Message::GameSelected("demo".into()));
    app.sync_banner.loading = false;
    app.refresh_visible();
    let request = app.refresh.visible_pending.unwrap();
    let stamp = app.visible_stamp(VisibleTarget::Detail("demo".into()));

    app.update(Message::GameSelected("other".into()));
    app.visible_read(VisibleRead {
        request,
        activity: app.activity_generation,
        stamp,
        data: VisibleData::Detail(
            Ok(SyncGameRow {
                id: "demo".into(),
                ..Default::default()
            }),
            Err("旧回包".into()),
        ),
    });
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
