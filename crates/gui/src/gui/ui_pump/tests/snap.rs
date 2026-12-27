use super::super::super::{
    Control, SnapMessage,
    SnapRequestKind::{Background, CopySave, Requested},
};
use super::*;
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering::Acquire},
    Arc,
};

fn message(pump: &UiPump, ui: &MemoryView, message: SnapMessage) {
    pump.state.borrow().snap_sender.send(message).unwrap();
    pump.apply_snap_messages(ui);
}

#[test]
fn snap_readiness_and_init_results_do_not_override_newer_generation() {
    let (pump, ui) = fixture();
    pump.state.borrow_mut().snap_generation = 2;
    pump.state.borrow_mut().asset_checks.snap_pending = true;
    ui.set_snap_initializing(true);
    message(&pump, &ui, SnapMessage::Initialized(1, Ok(())));
    message(&pump, &ui, SnapMessage::Readiness(1, Ok(())));
    message(&pump, &ui, SnapMessage::Progress(1, "过期进度".into()));
    assert!(ui.get_snap_initializing());
    assert!(pump.state.borrow().asset_checks.snap_pending);
    assert!(ui.snap_progress.borrow().is_empty());
    message(
        &pump,
        &ui,
        SnapMessage::Readiness(2, Err("组件校验失败".into())),
    );
    assert!(!*ui.snap_ready.borrow());
    assert!(!pump.state.borrow().asset_checks.snap_pending);
    assert_eq!(ui.snap_asset_detail.borrow().as_str(), "组件校验失败");
    message(&pump, &ui, SnapMessage::Readiness(2, Ok(())));
    assert!(*ui.snap_ready.borrow());
    assert!(ui.snap_asset_detail.borrow().is_empty());
    message(&pump, &ui, SnapMessage::Progress(2, "正在校验".into()));
    assert_eq!(ui.snap_progress.borrow().as_str(), "正在校验");

    pump.state.borrow_mut().snap_init_cancel = Some(Arc::new(AtomicBool::new(false)));
    message(&pump, &ui, SnapMessage::Initialized(2, Ok(())));
    assert!(!ui.get_snap_initializing() && *ui.snap_ready.borrow());
    assert!(ui.snap_progress.borrow().is_empty());
    assert!(pump.state.borrow().snap_init_cancel.is_none());
    assert_eq!(effects(&ui), [Effect::EnsureSnap]);
    ui.stopping.set(true);
    pump.state.borrow_mut().close_after = true;
    message(&pump, &ui, SnapMessage::Initialized(2, Ok(())));
    assert_eq!(effects(&ui), [Effect::Quit]);

    message(
        &pump,
        &ui,
        SnapMessage::Initialized(2, Err("用户取消初始化".into())),
    );
    assert!(ui.snap_asset_status.borrow().contains("初始化已取消"));
    assert!(ui.get_snap_error().is_empty());
    message(
        &pump,
        &ui,
        SnapMessage::Initialized(2, Err("资产无法校验".into())),
    );
    assert_eq!(ui.get_snap_error(), "资产无法校验");
    assert_eq!(ui.snap_asset_detail.borrow().as_str(), "资产无法校验");
}

#[test]
fn snap_copy_saving_ignores_old_poll_then_reconciles_successful_reply() {
    let (pump, ui) = fixture();
    ui.set_snap_copy_hotkey("旧热键".into());
    ui.set_snap_copy_hotkey_draft("待保存热键".into());
    ui.set_snap_max_image_kb("1024".into());
    ui.set_snap_max_image_kb_draft("2048".into());
    ui.set_snap_copy_saving(true);
    ui.set_snap_request_pending(true);
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":true,"copy_hotkey":"轮询旧热键","max_image_bytes":1024000})),
            Background,
        ),
    );
    message(&pump, &ui, SnapMessage::Service(Err("旧轮询失联".into()), Background));
    assert!(ui.snap_copy_settings_error.borrow().is_empty());
    assert!(ui.get_snap_copy_saving() && *ui.snap_request_pending.borrow());
    assert_eq!(ui.get_snap_copy_hotkey(), "轮询旧热键");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "待保存热键");
    assert_eq!(ui.get_snap_max_image_kb_draft(), "2048");
    message(
        &pump,
        &ui,
        SnapMessage::Service(Ok(json!({"ok":true,"settings_pending":true})), CopySave),
    );
    assert!(ui.get_snap_copy_saving() && ui.get_snap_copy_confirming());
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(
                json!({"ok":true,"copy_hotkey":"后台生效","max_image_bytes":2048000,"copy_available":true}),
            ),
            Background,
        ),
    );
    assert!(
        !ui.get_snap_copy_saving()
            && !ui.get_snap_copy_confirming()
            && !*ui.snap_request_pending.borrow()
    );
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "后台生效");
    assert_eq!(ui.get_snap_max_image_kb_draft(), "2048");
    assert!(*ui.snap_copy_available.borrow());
}

#[test]
fn settings_errors_preserve_drafts_and_only_connection_errors_disconnect() {
    let (pump, ui) = fixture();
    ui.set_snap_copy_saving(true);
    ui.set_snap_copy_confirming(true);
    ui.set_snap_copy_hotkey_draft("待保存".into());
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":false,"copy_settings_error":"热键被占用","error":"请求拒绝"})),
            CopySave,
        ),
    );
    assert!(*ui.snap_connected.borrow());
    assert!(!ui.get_snap_copy_saving());
    assert_eq!(ui.snap_copy_settings_error.borrow().as_str(), "热键被占用");
    assert_eq!(ui.get_snap_error(), "请求拒绝");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "待保存");

    ui.set_snap_copy_saving(true);
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":true,"copy_settings_error":"写入失败","copy_hotkey":"仍是旧热键"})),
            CopySave,
        ),
    );
    assert!(!ui.get_snap_copy_saving());
    assert_eq!(ui.snap_copy_settings_error.borrow().as_str(), "写入失败");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "待保存");
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":true,"copy_settings_error":"轮询显示上次失败"})),
            Background,
        ),
    );
    assert_eq!(
        ui.snap_copy_settings_error.borrow().as_str(),
        "轮询显示上次失败"
    );

    ui.set_snap_copy_saving(true);
    message(
        &pump,
        &ui,
        SnapMessage::Service(Err("连接中断".into()), CopySave),
    );
    assert!(!*ui.snap_connected.borrow() && !*ui.snap_copy_available.borrow());
    assert!(!ui.get_snap_copy_saving());
    assert!(ui
        .snap_copy_settings_error
        .borrow()
        .contains("结果未确认"));
    assert_eq!(ui.get_snap_error(), "连接中断");
    message(
        &pump,
        &ui,
        SnapMessage::Service(Err("后台已从托盘退出；请重新启动".into()), Background),
    );
    assert!(ui.get_snap_error().is_empty());
    assert!(ui.snap_service_status.borrow().contains("后台已从托盘退出"));
}

#[test]
fn ocr_hotkey_label_requires_registration_confirmation_without_affecting_copy() {
    let (pump, ui) = fixture();
    let status = |value| message(&pump, &ui, SnapMessage::Service(Ok(value), Background));
    ui.set_snap_hotkey_draft("用户新草稿".into());

    status(json!({"ok":true,"hotkey":"Ctrl+Alt+O","hotkey_available":false,
        "copy_available":true}));
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "已配置热键（当前不可用）");
    assert_eq!(ui.get_snap_hotkey(), "Ctrl+Alt+O");
    assert_eq!(ui.get_snap_hotkey_draft(), "用户新草稿");
    assert!(*ui.snap_copy_available.borrow());

    status(json!({"ok":true,"hotkey":"Ctrl+Alt+Q","hotkey_available":true,
        "copy_available":true}));
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "当前生效热键");
    assert_eq!(ui.get_snap_hotkey(), "Ctrl+Alt+Q");
    status(json!({"ok":false,"error":"保存被拒绝"}));
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "当前生效热键");

    // 旧后台只确认设置，不确认注册；不能沿用上一次确认。
    status(json!({"ok":true,"hotkey":"Ctrl+Alt+Q","copy_available":true}));
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "热键（注册状态未知）");
    assert!(*ui.snap_copy_available.borrow());

    status(json!({"ok":true,"hotkey":"Ctrl+Alt+Q","hotkey_available":true,
        "copy_available":true,"exiting":true}));
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "热键（后台退出中）");
    assert!(!*ui.snap_copy_available.borrow());

    message(&pump, &ui, SnapMessage::Service(Err("连接中断".into()), Background));
    assert_eq!(ui.snap_model.borrow().as_str(), "unknown");
    assert_eq!(ui.snap_task.borrow().as_str(), "unknown");
    assert_eq!(ui.snap_hotkey_status.borrow().as_str(), "热键（待后台确认）");
    assert_eq!(ui.get_snap_hotkey(), "Ctrl+Alt+Q");
    assert_eq!(ui.get_snap_hotkey_draft(), "用户新草稿");
}

#[test]
fn service_poll_tracks_effective_values_without_discarding_edits_and_exit_cancels_all_work() {
    let (pump, ui) = fixture();
    ui.set_snap_error("上次失败".into());
    ui.set_snap_autostart_draft(true);
    ui.set_snap_hotkey_draft("编辑中的热键".into());
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(
                json!({"ok":true,"model":"ready","task":"watching","hotkey":"Ctrl+Q","autostart":false,"copy_hotkey":"Ctrl+C","max_image_bytes":1024000}),
            ),
            Background,
        ),
    );
    assert_eq!(ui.snap_model.borrow().as_str(), "ready");
    assert_eq!(ui.snap_task.borrow().as_str(), "watching");
    assert_eq!(ui.get_snap_hotkey(), "Ctrl+Q");
    assert_eq!(ui.get_snap_hotkey_draft(), "编辑中的热键");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "Ctrl+C");
    assert_eq!(ui.get_snap_max_image_kb_draft(), "1024");
    assert!(ui.get_snap_autostart_draft());
    assert!(ui.get_snap_error().is_empty());

    ui.set_snap_hotkey_draft("Ctrl+Q".into());
    ui.set_snap_autostart_draft(false);
    *ui.snap_copy_recording.borrow_mut() = true;
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(
                json!({"ok":true,"hotkey":"Ctrl+W","autostart":true,"copy_hotkey":"Ctrl+Shift+C","max_image_bytes":0,"error":"正在识别"}),
            ),
            Background,
        ),
    );
    assert_eq!(ui.get_snap_hotkey_draft(), "Ctrl+W");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "Ctrl+C");
    assert_eq!(ui.get_snap_copy_hotkey(), "Ctrl+Shift+C");
    assert_eq!(ui.get_snap_max_image_kb(), "1024");
    assert!(ui.get_snap_autostart_draft());
    assert_eq!(ui.get_snap_error(), "正在识别");

    let control = Arc::new(Control::default());
    let cancellation = Arc::new(AtomicBool::new(false));
    pump.state.borrow_mut().control = Some(control.clone());
    pump.state.borrow_mut().convert_cancel = Some(cancellation.clone());
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":true,"exiting":true,"copy_available":true})),
            Requested,
        ),
    );
    assert!(control.is_cancelled() && cancellation.load(Acquire));
    assert!(!*ui.snap_copy_available.borrow());
    assert!(ui.snap_service_status.borrow().contains("随后退出后台"));
    assert!(ui.get_snap_error().is_empty());
}

#[test]
fn snap_save_rejection_without_diagnostic_preserves_last_good_effective_settings() {
    let (pump, ui) = fixture();
    ui.set_snap_copy_saving(true);
    ui.set_snap_copy_confirming(true);
    ui.set_snap_request_pending(true);
    ui.set_snap_copy_hotkey("已生效".into());
    ui.set_snap_copy_hotkey_draft("用户新草稿".into());
    message(
        &pump,
        &ui,
        SnapMessage::Service(
            Ok(json!({"ok":false,"copy_settings_error":"","copy_hotkey":"无效响应中的值"})),
            CopySave,
        ),
    );

    assert!(*ui.snap_connected.borrow());
    assert!(!ui.get_snap_copy_saving() && !ui.get_snap_copy_confirming());
    assert!(!*ui.snap_request_pending.borrow());
    assert_eq!(ui.get_snap_copy_hotkey(), "已生效");
    assert_eq!(ui.get_snap_copy_hotkey_draft(), "用户新草稿");
    assert_eq!(ui.get_snap_error(), "截图服务拒绝请求");
    assert_eq!(
        ui.snap_copy_settings_error.borrow().as_str(),
        "图片复制设置保存失败"
    );
}
