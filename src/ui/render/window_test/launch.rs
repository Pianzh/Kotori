use super::super::*;
use super::{count, show_tab};
use crate::ui::test_support::ui_game;
use i_slint_backend_testing::ElementHandle;
use std::cell::Cell;
use std::rc::Rc;

#[test]
fn launch_options() {
    let mut fixture = super::ui();
    let ui = &mut fixture;
    ui.window
        .window()
        .set_size(slint::LogicalSize::new(1120.0, 1800.0));
    ui.app.wine_runtime_form.catalog = Some(WineRuntimeCatalog {
        runtimes: vec![WineRuntime {
            id: "proton-custom".into(),
            name: "Local Proton".into(),
            kind: WineRuntimeKind::Proton,
            path: "/opt/proton".into(),
            prefix: Some("/compat/game/pfx".into()),
        }],
        default_runtime: "proton-custom".into(),
    });

    show_tab(ui, Tab::Settings);
    render(ui);
    assert_eq!(count(ui, "WineRuntimesSettings"), usize::from(!IS_WINDOWS));
    let row = ui
        .window
        .global::<WineRuntimesBoard>()
        .get_rows()
        .row_data(0)
        .unwrap();
    assert!(row.is_default);
    assert_eq!(row.prefix.as_str(), "/compat/game/pfx");
    if !IS_WINDOWS {
        ui.app
            .update(Message::WineRuntimeEdit(WineRuntimeEdit::Open(
                "proton-custom".into(),
            )));
        render(ui);
        let wine = ui.window.global::<WineRuntimesBoard>();
        assert!(wine.get_editing());
        assert_eq!(wine.get_prefix().as_str(), "/compat/game/pfx");
    }

    show_tab(ui, Tab::Games);
    let game = ui_game();
    ui.app.selected = Some(game.id.clone());
    ui.app.games = vec![game.clone()];
    ui.app.draft = Some(Draft::from_game(&game));
    ui.window.set_game_open(true);
    render(ui);
    for ms in [40, 800] {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(ms));
    }
    let loads = Rc::new(Cell::new(0));
    let board = ui.window.global::<GameLaunchBoard>();
    board.on_load_runtimes({
        let loads = loads.clone();
        move || loads.set(loads.get() + 1)
    });
    assert_eq!(count(ui, "GameLaunchOptions"), 0);
    assert_eq!(loads.get(), 0);
    let button = ElementHandle::find_by_element_id(&ui.window, "GameLaunchGroup::launch-options")
        .next()
        .expect("启动设置入口应可见");
    let position = button.absolute_position();
    let size = button.size();
    super::super::hit_test::click(
        &ui.window,
        slint::LogicalPosition::new(
            position.x + size.width / 2.0,
            position.y + size.height / 2.0,
        ),
    );
    assert_eq!(
        loads.get(),
        usize::from(!IS_WINDOWS),
        "点击启动设置应按需读取清单，按钮位置 {position:?}，尺寸 {size:?}"
    );
    assert_eq!(count(ui, "GameLaunchOptions"), 1);
    assert_eq!(count(ui, "ComboBox"), usize::from(!IS_WINDOWS));
    if !IS_WINDOWS {
        let game = ui.window.global::<GameLaunchBoard>();
        assert_eq!(
            game.get_runtime_ids().iter().collect::<Vec<_>>(),
            ["", "system", "proton-custom"]
        );
        assert_eq!(game.get_runtime_index(), 0);
    }

    ui.window.set_is_windows(true);
    assert_eq!(count(ui, "GameLaunchOptions"), 1);
    assert_eq!(count(ui, "ComboBox"), 0);
    ui.window.set_is_windows(IS_WINDOWS);
    ui.window.set_game_open(false);
    ui.app.selected = None;
    ui.app.draft = None;
    ui.app.wine_runtime_form.catalog = None;
    ui.app.wine_runtime_form.draft = None;
}
