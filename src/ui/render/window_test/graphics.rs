//! 通过设置页的真实按钮和输入事件验证启动显卡、环境文本和草稿。

use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use slint::platform::{Key, PointerEventButton, WindowEvent};

use super::super::*;
use super::{count, show_tab};

pub(super) fn settings_panel(window: &AppWindow) {
    const ENVIRONMENT: &str = "PATH=/usr/bin\nEXAMPLE=明文\n";
    const EFFECTIVE: &str = "PATH=/usr/bin\nEXAMPLE=启动值\n";
    const ORIGINAL: &str = "EXAMPLE=启动值\n";
    const REFRESHED: &str = "EXAMPLE=新的启动值\nunset MESA_DEBUG\n";

    // 设置页的展开区要同时露出编辑器和两个预览，才能用指针实际点击这些控件。
    let original_size = window.window().size();
    window
        .window()
        .set_size(slint::LogicalSize::new(1120.0, 3200.0));
    with_ui(|ui| {
        show_tab(ui, Tab::Settings);
        ui.app.daemon_startup = daemon_startup::StartupState::Ready;
        ui.app.graphics.snapshot = serde_json::from_value(serde_json::json!({
            "gpu": "pci:missing",
            "devices": [
                {"id":"direct", "label":"Direct", "direct_supported":true},
                {"id":"unknown", "label":"Unknown"}
            ],
            "environment": ENVIRONMENT,
            "effective": EFFECTIVE,
            "overrides": ORIGINAL
        }))
        .unwrap();
        ui.app.graphics.loaded = true;
        render(ui);
    });
    let board = window.global::<GraphicsBoard>();
    let toggle = "GraphicsSettings::environment-toggle";
    let animate = || {
        // 切回后先实例化页面和定时器，再触发入场动画，避免按下和抬起之间按钮移走。
        for ms in [0, 40] {
            mock_elapsed_time(Duration::from_millis(ms));
            if let Some(button) = ElementHandle::find_by_element_id(window, toggle).next() {
                let _ = button.absolute_position();
            }
        }
        mock_elapsed_time(Duration::from_millis(800));
    };
    animate();
    assert_eq!(board.get_device_ids().row_data(0).unwrap().as_str(), "");
    assert!(board.get_gpu_missing());
    assert_eq!(board.get_gpu_index(), 3);
    assert!(
        board
            .get_device_labels()
            .row_data(1)
            .unwrap()
            .contains("仅 Wine 直启")
    );
    assert!(
        board
            .get_device_writable()
            .iter()
            .eq([true, true, false, false])
    );

    let count_panels = || with_ui(|ui| count(ui, "GraphicsEnvironmentPanel"));
    let element = |id| {
        ElementHandle::find_by_element_id(window, id)
            .next()
            .unwrap_or_else(|| panic!("找不到控件 {id}"))
    };
    let click = |id| element(id).mock_single_click(PointerEventButton::Left);
    let draft_input = || element("GraphicsEditor::draft-input");
    let draft_value = || draft_input().accessible_value().unwrap();

    assert_eq!(count_panels(), 0);
    click(toggle);
    assert_eq!(count_panels(), 1);
    let preview = element("GraphicsTextPreview::preview");
    assert!(draft_input().absolute_position().y < preview.absolute_position().y);
    let previews: Vec<_> =
        ElementHandle::find_by_element_id(window, "GraphicsTextPreview::preview")
            .map(|item| item.accessible_value().unwrap())
            .collect();
    assert_eq!(previews, [ENVIRONMENT, EFFECTIVE]);
    assert_eq!(draft_value(), ORIGINAL);

    click("GraphicsTextPreview::copy-text");
    draft_input().mock_single_click(PointerEventButton::Left);
    let control = Key::Control.into();
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: control });
    for key in ["a", "v"] {
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }
    window.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert_eq!(draft_value(), ENVIRONMENT);

    click(toggle);
    assert_eq!(count_panels(), 0);
    click(toggle);
    assert_eq!(count_panels(), 1, "折叠后应能再次展开");
    assert_eq!(draft_value(), ENVIRONMENT);

    click("GraphicsSettings::environment-reload");
    assert!(with_ui(|ui| ui.app.graphics.loading));
    with_ui(|ui| {
        ui.app.graphics.loading = false;
        ui.app.graphics.snapshot.overrides = REFRESHED.into();
        render(ui);
    });
    assert_eq!(board.get_baseline(), ORIGINAL);
    assert_eq!(draft_value(), ENVIRONMENT);

    click("GraphicsEditor::save-draft");
    assert!(with_ui(|ui| ui.app.graphics.saving_overrides));
    with_ui(|ui| {
        ui.app.graphics.busy = false;
        ui.app.graphics.error = Some("覆盖冲突".into());
        show_tab(ui, Tab::Games);
        render(ui);
    });
    assert_eq!(count_panels(), 0);
    assert!(board.get_environment().is_empty());

    with_ui(|ui| {
        show_tab(ui, Tab::Settings);
        render(ui);
    });
    animate();
    assert_eq!(count_panels(), 0);
    click(toggle);
    assert_eq!(count_panels(), 1, "切回设置后应能再次展开");
    assert_eq!(draft_value(), ENVIRONMENT);
    click("GraphicsEditor::discard-draft");
    assert_eq!(board.get_baseline(), REFRESHED);
    assert_eq!(draft_value(), REFRESHED);

    // 保存成功时采用后端的规范化文本，即使回包到达前已经折叠。
    board.set_draft("EXAMPLE=本地".into());
    click("GraphicsEditor::save-draft");
    assert!(with_ui(|ui| ui.app.graphics.saving_overrides));
    click(toggle);
    with_ui(|ui| {
        ui.app.graphics.busy = false;
        ui.app.graphics.overrides_saved += 1;
        ui.app.graphics.snapshot.overrides = "EXAMPLE=本地\nunset MESA_DEBUG\n".into();
        render(ui);
    });
    click(toggle);
    assert_eq!(draft_value(), "EXAMPLE=本地\nunset MESA_DEBUG\n");
    assert_eq!(board.get_baseline(), draft_value());

    window.set_is_windows(true);
    assert_eq!(with_ui(|ui| count(ui, "GraphicsGpuSettings")), 0);
    window.window().set_size(original_size);
}
