//! 在设置页通过真实按钮和输入事件验证启动显卡和环境区。

use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use slint::platform::{PointerEventButton, WindowEvent};

use super::super::*;
use super::{count, show_tab};

pub(super) fn settings_panel(window: &AppWindow) {
    with_ui(|ui| {
        show_tab(ui, Tab::Settings);
        ui.app.daemon_startup = daemon_startup::StartupState::Ready;
        ui.app.graphics.snapshot = serde_json::from_value(serde_json::json!({
            "gpu": "pci:missing",
            "devices": [
                {"id":"direct", "label":"Direct", "direct_supported":true},
                {"id":"unknown", "label":"Unknown"}
            ],
            "variables": [
                {"name":"PATH", "effective":"/usr/bin", "mode":"inherit", "sensitive":false},
                {"name":"SECRET", "effective":"example", "mode":"inherit", "sensitive":true}
            ]
        }))
        .unwrap();
        ui.app.graphics.revealed = Some("SECRET".into());
        render(ui);
    });
    let board = window.global::<GraphicsBoard>();
    for ms in [40, 700] {
        mock_elapsed_time(Duration::from_millis(ms));
    }
    assert_eq!(board.get_device_ids().row_data(0).unwrap().as_str(), "");
    assert!(board.get_gpu_missing());
    assert_eq!(board.get_gpu_index(), 3);
    let direct_label = board.get_device_labels().row_data(1).unwrap();
    assert!(direct_label.contains("仅 Wine 直启"));
    assert!(
        board
            .get_device_writable()
            .iter()
            .eq([true, true, false, false])
    );
    let masked = board.get_variables().row_data(1).unwrap().effective;
    assert_eq!(masked, "••••（已隐藏）");

    let count_rows = || with_ui(|ui| count(ui, "GraphicsEnvironmentRow"));
    let element = |id| {
        ElementHandle::find_by_element_id(window, id)
            .next()
            .unwrap_or_else(|| panic!("找不到控件 {id}"))
    };
    let click = |id| element(id).mock_single_click(PointerEventButton::Left);
    let draft_value = || {
        element("DraftInput::value-input")
            .accessible_value()
            .unwrap()
    };

    assert_eq!(count_rows(), 0);
    click("GraphicsSettings::environment-toggle");
    assert_eq!(count_rows(), 2);
    let list_size = element("GraphicsEnvironmentPanel::environment-list").size();
    assert!(list_size.height <= 288.0);
    click("GraphicsEnvironmentPanel::variable-search");
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "pat".into() });
    assert_eq!(count_rows(), 1);
    assert!(!with_ui(
        |ui| ui.app.graphics.busy || ui.app.graphics.loading
    ));
    click("GraphicsEnvironmentRow::edit-variable");
    assert_eq!(draft_value(), "/usr/bin");

    click("GraphicsSettings::environment-toggle");
    assert_eq!(count_rows(), 0);
    assert!(with_ui(|ui| ui.app.graphics.revealed.is_none()));
    click("GraphicsSettings::environment-toggle");
    assert!(draft_value().is_empty());

    window.set_is_windows(true);
    assert_eq!(with_ui(|ui| count(ui, "GraphicsGpuSettings")), 0);
    click("GraphicsSettings::environment-reload");
    assert!(with_ui(|ui| ui.app.graphics.loading));
}
