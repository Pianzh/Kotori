use super::*;
use RootSaveEvent::*;

fn editor() -> (App, UiGame) {
    let mut app = App::new().0;
    let game = crate::ui::test_support::ui_game();
    app.games = vec![game.clone()];
    app.selected = Some(game.id.clone());
    app.draft = Some(Draft::from_game(&game));
    (app, game)
}

#[test]
fn numbered_conversion_choices_replace_only_one_ascii_run_in_basename() {
    assert_eq!(numbered_options("SAVE01.DAT"), ["SAVE{数字}.DAT"]);
    assert_eq!(
        numbered_options("d2/SAVE01-33-１.DAT"),
        ["d2/SAVE{数字}-33-１.DAT", "d2/SAVE01-{数字}-１.DAT"]
    );
    assert!(numbered_options("d2/SAVE１.DAT").is_empty());
}

#[test]
fn preview_messages_do_not_cross_rule_edits_or_page_reentry() {
    let (mut app, game) = editor();
    app.update_root_saves(Toggle(true));
    app.update_root_saves(Add(2));
    app.update_root_saves(Edit(0, "SAVE{数字}.DAT".into()));
    assert_eq!(app.update_root_saves(Preview).into_effects().len(), 1);
    let first = app.root_save_request;
    app.update_root_saves(Edit(0, "SLOT{数字}.DAT".into()));
    app.update_root_saves(Preview);
    let second = app.root_save_request;
    app.update_root_saves(Previewed(first, Ok(vec!["SAVE1.DAT".into()])));
    let preview = |app: &App| app.draft.as_ref().unwrap().root_save_editor.preview.clone();
    assert!(!preview(&app).unwrap().text.contains("SAVE1.DAT"));
    app.update_root_saves(Previewed(second, Ok(vec!["SLOT3.DAT".into()])));
    assert!(preview(&app).unwrap().text.contains("SLOT3.DAT"));
    app.update(Message::BackToList);
    app.update(Message::GameSelected(game.id));
    app.update_root_saves(Toggle(true));
    app.update_root_saves(Previewed(second, Ok(vec!["SLOT3.DAT".into()])));
    assert!(preview(&app).is_none());
}

#[test]
fn browsing_a_numbered_sample_waits_for_a_specific_conversion() {
    let (mut app, game) = editor();
    app.picker = Some(Ok(()));
    app.update_root_saves(Toggle(true));
    app.update_root_saves(Add(2));
    assert_eq!(app.update_root_saves(Browse(0)).into_effects().len(), 1);
    app.update_root_saves(Picked(
        app.root_save_request,
        0,
        game.game_dir,
        Ok(Some("SAVE01-02.DAT".into())),
    ));
    let rule = |app: &App| app.draft.as_ref().unwrap().save_paths[0].rules[0].clone();
    assert_eq!(rule(&app).path(), "");
    assert_eq!(app.update_root_saves(Convert(1)).into_effects().len(), 1);
    assert_eq!(rule(&app).path(), "SAVE01-{数字}.DAT");
}

#[test]
fn manual_save_keeps_the_sent_rules_as_the_next_edit_base() {
    let (mut app, _) = editor();
    app.update_root_saves(Toggle(true));
    app.update_root_saves(Add(0));
    app.update_root_saves(Edit(0, "first.dat".into()));
    assert!(app.save_in_flight.is_none());
    assert_eq!(
        app.update(Message::SaveGroup(SaveScope::Saves))
            .into_effects()
            .len(),
        1
    );
    app.update_root_saves(Edit(0, "second.dat".into()));
    app.update(Message::ProfileSaved(app.autosave_generation, Ok(())));
    let draft = app.draft.as_ref().unwrap();
    assert_eq!(draft.save_paths_original[0].rules[0].path(), "first.dat");
    assert_eq!(draft.save_paths[0].rules[0].path(), "second.dat");
    assert!(draft.save_paths_changed());
}
