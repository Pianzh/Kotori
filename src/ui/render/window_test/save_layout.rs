use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, LogicalSize};

use super::*;

fn by_id(window: &AppWindow, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(window, id)
        .next()
        .unwrap_or_else(|| panic!("找不到 {id}"))
}

fn top(element: &ElementHandle) -> f32 {
    element.absolute_position().y
}

fn bottom(element: &ElementHandle) -> f32 {
    top(element) + element.size().height
}

fn right(element: &ElementHandle) -> f32 {
    element.absolute_position().x + element.size().width
}

fn ordered(first: &ElementHandle, second: &ElementHandle, context: &str) {
    assert!(
        bottom(first) <= top(second) + 1.0,
        "{context}：前一个元素底边 {} 压到后一个元素顶边 {}",
        bottom(first),
        top(second),
    );
}

fn check_layout(window: &AppWindow, root_mode: bool, context: &str) -> f32 {
    let save_divider = by_id(window, "GameSavesGroup::save-divider");
    let mut ordinary_rows = ElementHandle::find_by_element_type_name(window, "SaveRow");
    let description = if root_mode {
        assert!(ordinary_rows.next().is_none(), "{context}：普通行仍可见");
        by_id(window, "RootSaveForm::root-description")
    } else {
        by_id(window, "GameSavesGroup::ordinary-description")
    };
    let row = if root_mode {
        let row = by_id(window, "RootSaveForm::rule-row");
        ordered(&description, &row, context);
        row
    } else {
        let divider = by_id(window, "GameSavesGroup::ordinary-divider");
        let row = ordinary_rows.next().expect("普通存档行应显示");
        ordered(&description, &divider, context);
        ordered(&divider, &row, context);
        row
    };
    assert!(row.size().height > 0.0, "{context}：存档行没有高度");
    ordered(&row, &save_divider, context);
    let actions = by_id(window, "GameSavesGroup::save-actions");
    ordered(&save_divider, &actions, context);
    let card = ElementHandle::find_by_element_type_name(window, "GameSavesGroup")
        .next()
        .unwrap();
    assert!(
        bottom(&actions) <= bottom(&card) + 1.0,
        "{context}：卡片没有包住保存操作行"
    );
    assert!(
        right(&description) <= right(&card) + 1.0 && right(&row) <= right(&card) + 1.0,
        "{context}：说明或存档行超出卡片宽度"
    );
    let viewport = window
        .window()
        .size()
        .to_logical(window.window().scale_factor());
    assert!(
        right(&card) <= viewport.width + 1.0,
        "{context}：卡片超出窗口宽度"
    );
    description.size().height
}

#[test]
fn save_locations_layout_keeps_wrapped_help_above_controls() {
    let ui = ui();
    let window = &ui.window;
    window.set_algo_options(Rc::new(VecModel::from(vec!["默认".into()])).into());
    window.set_save_kinds(
        Rc::new(VecModel::from(vec![
            "windows".into(),
            "relative".into(),
            "absolute".into(),
        ]))
        .into(),
    );
    ui.saves.set_vec(vec![SaveItem {
        kind: 1,
        path: "savedata".into(),
        ..Default::default()
    }]);
    let board = window.global::<RootSaveBoard>();
    board.set_rows(
        Rc::new(VecModel::from(vec![RootSaveRow {
            kind: 2,
            path: "SAVE{数字}.DAT".into(),
        }]))
        .into(),
    );
    window.set_game_open(true);

    for (width, font_size) in [(1200.0, 14.0), (1000.0, 14.0), (1000.0, 21.0)] {
        window.window().set_size(LogicalSize::new(width, 2600.0));
        window.set_ui_font_size(font_size);
        for root_mode in [false, true, false] {
            board.set_enabled(root_mode);
            let context = format!("{width}px / {font_size}px / 根目录模式={root_mode}");
            window.set_path_hint("".into());
            let plain = check_layout(window, root_mode, &context);
            window.set_path_hint(
                "文件选择器暂不可用。\n这里仍可以手动输入路径。\n请使用游戏目录内的相对路径。"
                    .into(),
            );
            let with_hint = check_layout(window, root_mode, &format!("{context} / 多行提示"));
            assert!(
                with_hint >= plain + font_size,
                "{context}：多行提示没有撑开文本布局"
            );
        }
    }
}
