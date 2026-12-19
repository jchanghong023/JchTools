//! 热键设置保存与迟到回执（S8-01）回归：回执状态机由直投递
//! Command 驱动，不创建托盘窗口、不注册全局热键、不访问注册表
//!（开机启动取值注入 Absent/Current 使更新判定短路）。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::fs;

// F41 / O-14：组合字符串相同不代表它已注册。同值保存进入待确认后，
// 等待时限耗尽不等于失败：须保留pending，直到托盘明确回执；
// 明确失败才上报，明确成功才落盘。
#[test]
fn same_hotkey_pending_timeout_keeps_saving_context() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.settings.save(temp.path())?;
    let saved = fs::read(temp.path().join("settings.json"))?;
    service.pending_hotkey = Some(PendingHotkey::Saving {
        hotkey: "Ctrl+Alt+O".into(),
        old_hotkey: "Ctrl+Alt+O".into(),
        old_autostart: AutostartValue::Absent,
        autostart: false,
    });
    // 待确认期间拒绝再次保存。
    assert!(service.save_settings("Ctrl+Alt+O", false).is_err());
    service.handle(Command::HotkeyReceiptTimedOut);
    assert!(matches!(
        service.pending_hotkey,
        Some(PendingHotkey::Saving { .. })
    ));
    assert!(service.settings.warning.is_some(), "超时未确认不得清除警告");
    assert_eq!(fs::read(temp.path().join("settings.json"))?, saved);
    service.handle(Command::HotkeyReplaced(Err("快捷键仍被占用".into())));
    assert!(service.pending_hotkey.is_none());
    assert_eq!(service.settings.warning.as_deref(), Some("快捷键仍被占用"));
    assert_eq!(fs::read(temp.path().join("settings.json"))?, saved);
    // 迟到成功（同值确认）才提交：Absence+关闭 不触发自启更新，文件落盘。
    service.pending_hotkey = Some(PendingHotkey::Saving {
        hotkey: "Ctrl+Alt+O".into(),
        old_hotkey: "Ctrl+Alt+O".into(),
        old_autostart: AutostartValue::Absent,
        autostart: false,
    });
    service.handle(Command::HotkeyReplaced(Ok(())));
    assert!(service.pending_hotkey.is_none());
    assert!(service.settings.warning.is_none());
    assert_eq!(status_of(&service)["hotkey"], "Ctrl+Alt+O");
    Ok(())
}

// 覆盖 S8-01：保存回执迟到成功时按成功处理——内存与文件一致落地新键，
// 回执到达前两者保持旧值。
#[test]
fn delayed_success_receipt_commits_new_hotkey() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.pending_hotkey = Some(PendingHotkey::Saving {
        hotkey: "Ctrl+Shift+PageDown".into(),
        old_hotkey: "Ctrl+Alt+O".into(),
        old_autostart: AutostartValue::Absent,
        autostart: false,
    });
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O", "回执前内存保持旧键");
    assert!(!temp.path().join("settings.json").exists());
    service.handle(Command::HotkeyReplaced(Ok(())));
    assert_eq!(service.settings.hotkey, "Ctrl+Shift+PageDown");
    assert!(service.pending_hotkey.is_none());
    assert!(service.settings.warning.is_none(), "成功收尾后不得残留警告");
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.path().join("settings.json"))?)?;
    assert_eq!(saved["hotkey"], "Ctrl+Shift+PageDown");
    assert_eq!(status_of(&service)["hotkey"], "Ctrl+Shift+PageDown");
    Ok(())
}

// 覆盖 S8-01：迟到回执为真失败（如快捷键冲突）时按失败上报——内存与
// 设置文件保持旧热键（托盘 Replace 的失败路径不改托盘状态，无需回滚）。
#[test]
fn delayed_hotkey_failure_reports_and_keeps_old() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.pending_hotkey = Some(PendingHotkey::Saving {
        hotkey: "Ctrl+Shift+PageDown".into(),
        old_hotkey: "Ctrl+Alt+O".into(),
        old_autostart: AutostartValue::Absent,
        autostart: false,
    });
    service.handle(Command::HotkeyReplaced(Err(
        "快捷键冲突；原快捷键保持有效".into()
    )));
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert!(
        service
            .settings
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("快捷键冲突")),
        "迟到失败必须上报真实原因"
    );
    assert!(service.pending_hotkey.is_none());
    assert!(
        !temp.path().join("settings.json").exists(),
        "失败路径不得落盘新热键"
    );
    Ok(())
}

// 覆盖 S8-01：等待线程的有界时限也耗尽（托盘长时间未泵消息）时的自愈——
// 旧键被重新排队（FIFO 排在仍在等待的新键替换之后），内存与文件保持旧键，
// 上报「确认超时」而非「更新失败」。
#[test]
fn hotkey_receipt_final_timeout_self_heals_to_old() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.pending_hotkey = Some(PendingHotkey::Saving {
        hotkey: "Ctrl+Shift+PageDown".into(),
        old_hotkey: "Ctrl+Alt+O".into(),
        old_autostart: AutostartValue::Absent,
        autostart: false,
    });
    service.handle(Command::HotkeyReceiptTimedOut);
    assert_eq!(
        service.settings.hotkey, "Ctrl+Alt+O",
        "回执最终超时后内存保持旧键（文件未写，重启一致）"
    );
    assert!(
        service
            .settings
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("快捷键确认超时")),
        "自愈路径上报确认超时与已排队恢复"
    );
    assert!(
        matches!(
            service.pending_hotkey,
            Some(PendingHotkey::Restoring { .. })
        ),
        "恢复操作也必须等待回执，不能假定旧键已恢复"
    );
    service.handle(Command::HotkeyReplaced(
        Err("原热键已被其他应用占用".into()),
    ));
    assert_eq!(service.settings.hotkey, "Ctrl+Shift+PageDown");
    assert!(service.pending_hotkey.is_none());
    Ok(())
}

// 覆盖 O-14：恢复旧键的等待超时不是注册失败，须继续持有回执上下文。
#[test]
fn restore_timeout_keeps_receipt_context_until_terminal_result(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.pending_hotkey = Some(PendingHotkey::Restoring {
        new_hotkey: "Ctrl+Shift+PageDown".into(),
    });
    service.handle(Command::HotkeyReceiptTimedOut);
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert!(matches!(
        service.pending_hotkey,
        Some(PendingHotkey::Restoring { .. })
    ));
    assert!(service.save_settings("Ctrl+Alt+O", false).is_err());
    service.handle(Command::HotkeyReplaced(Ok(())));
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert!(service.pending_hotkey.is_none());
    assert_eq!(service.settings.warning.as_deref(), Some("原快捷键已恢复"));
    Ok(())
}

#[test]
fn copy_settings_reject_invalid_input_and_collisions_without_saving(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.settings.save(temp.path())?;
    let before = fs::read(temp.path().join("settings.json"))?;
    let old_key = service.settings.copy_hotkey.clone();
    let old_limit = service.settings.max_image_bytes;
    for value in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::json!("200000"),
        serde_json::Value::Null,
    ] {
        let response = service.pipe(&serde_json::json!({
            "command":"save-copy-settings", "copy_hotkey":"Ctrl+Shift+F9", "max_image_bytes":value
        }));
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()));
    }
    assert!(service.save_copy_settings("Alt+Ctrl+O", 200_000).is_err());
    assert!(service.save_settings("Alt+Ctrl+C", false).is_err());
    assert_eq!(service.settings.copy_hotkey, old_key);
    assert_eq!(service.settings.max_image_bytes, old_limit);
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert_eq!(fs::read(temp.path().join("settings.json"))?, before);
    Ok(())
}

#[test]
fn copy_settings_save_failure_retains_previous_values() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    let old_key = service.settings.copy_hotkey.clone();
    let old_limit = service.settings.max_image_bytes;
    // 确认同值热键后模拟设置路径不可替换，既不注册真实热键，也不改自启项。
    fs::create_dir(temp.path().join("settings.json"))?;
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
        hotkey: old_key.clone(),
        old_hotkey: old_key.clone(),
        max_image_bytes: 200_001,
    });
    service.handle(Command::CopyHotkeyReplaced(Ok(())));
    assert!(service.pending_copy_hotkey.is_none());
    assert_eq!(service.settings.copy_hotkey, old_key);
    assert_eq!(service.settings.max_image_bytes, old_limit);
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert!(service
        .settings
        .warning
        .as_deref()
        .is_some_and(|reason| reason.contains("设置")));
    assert!(temp.path().join("settings.json").is_dir());
    Ok(())
}

#[test]
fn copy_hotkey_late_failure_keeps_saved_values() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.settings.save(temp.path())?;
    let before = fs::read(temp.path().join("settings.json"))?;
    let old_key = service.settings.copy_hotkey.clone();
    let old_limit = service.settings.max_image_bytes;
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
        hotkey: "Ctrl+Shift+F9".into(),
        old_hotkey: old_key.clone(),
        max_image_bytes: 200_000,
    });
    assert!(service.save_settings("Ctrl+Alt+O", false).is_err());
    service.handle(Command::CopyHotkeyReplaced(
        Err("图片复制快捷键冲突".into()),
    ));
    assert!(service.pending_copy_hotkey.is_none());
    assert_eq!(service.settings.copy_hotkey, old_key);
    assert_eq!(service.settings.max_image_bytes, old_limit);
    assert_eq!(fs::read(temp.path().join("settings.json"))?, before);
    assert_eq!(
        service.settings.warning.as_deref(),
        Some("图片复制快捷键冲突")
    );
    Ok(())
}

// O-14：消息队列仍存活不代表复制热键已经注册。
#[test]
fn copy_fix_unregistered_hotkey_is_not_reported_available() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let (service, _) = ready_busy_service(temp.path());
    assert!(service.tray.is_available());
    assert_eq!(status_of(&service)["copy_available"], false);
    Ok(())
}

// O-14/O-30：OCR 资产故障不能遮蔽用户需要处理的快捷键冲突。
#[test]
fn copy_fix_model_error_does_not_hide_hotkey_warning() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _) = ready_busy_service(temp.path());
    service.model = ModelState::Error;
    service.model_error = Some("OCR 资产未就绪".into());
    service.settings.warning = Some("图片复制快捷键冲突".into());
    let status = status_of(&service);
    let error = status["error"].as_str().ok_or("应包含故障说明")?;
    assert!(error.contains("OCR 资产未就绪"));
    assert!(error.contains("图片复制快捷键冲突"));
    Ok(())
}

// O-15：迟到保存失败必须提供独立终态，不能让 GUI 把模型错误当保存结果。
#[test]
fn copy_fix_late_save_failure_exposes_terminal_error() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.model_error = Some("OCR 资产未就绪".into());
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
        hotkey: "Ctrl+Shift+F9".into(),
        old_hotkey: service.settings.copy_hotkey.clone(),
        max_image_bytes: 200_001,
    });
    service.handle(Command::CopyHotkeyReplaced(
        Err("图片复制快捷键冲突".into()),
    ));
    let status = status_of(&service);
    assert_eq!(status["settings_pending"], false);
    assert_eq!(status["copy_settings_error"], "图片复制快捷键冲突");
    assert_eq!(status["copy_hotkey"], DEFAULT_COPY_HOTKEY);
    assert_eq!(status["max_image_bytes"], DEFAULT_MAX_IMAGE_BYTES);
    Ok(())
}

#[test]
fn copy_receipt_timeout_with_same_key_restores_pending() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
        hotkey: service.settings.copy_hotkey.clone(),
        old_hotkey: service.settings.copy_hotkey.clone(),
        max_image_bytes: 200_001,
    });
    service.handle(Command::CopyHotkeyReceiptTimedOut);
    assert!(matches!(
        service.pending_copy_hotkey,
        Some(PendingCopyHotkey::Saving { .. })
    ));
    assert!(service
        .settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("等待托盘确认")));
    Ok(())
}

#[test]
fn copy_restoring_receipt_paths_reconcile_to_terminal_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    // 超时：保留 Restoring 上下文。
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Restoring {
        new_hotkey: "Ctrl+Shift+F9".into(),
    });
    service.handle(Command::CopyHotkeyReceiptTimedOut);
    assert!(matches!(
        service.pending_copy_hotkey,
        Some(PendingCopyHotkey::Restoring { .. })
    ));
    // 成功：提示已恢复。
    service.handle(Command::CopyHotkeyReplaced(Ok(())));
    assert!(service.pending_copy_hotkey.is_none());
    assert_eq!(
        service.settings.warning.as_deref(),
        Some("原图片复制快捷键已恢复")
    );
    // 失败：内存纠正为新键并独立上报。
    service.pending_copy_hotkey = Some(PendingCopyHotkey::Restoring {
        new_hotkey: "Ctrl+Shift+F9".into(),
    });
    service.handle(Command::CopyHotkeyReplaced(Err("占用".into())));
    assert!(service.pending_copy_hotkey.is_none());
    assert_eq!(service.settings.copy_hotkey, "Ctrl+Shift+F9");
    assert!(service
        .copy_settings_error
        .as_deref()
        .is_some_and(|error| error.contains("Ctrl+Shift+F9")));
    Ok(())
}

#[test]
fn begin_model_load_with_dead_worker_channel_degrades_to_error() {
    let temp = tempfile::tempdir().unwrap();
    let (mut service, work_rx) = ready_busy_service(temp.path());
    drop(work_rx);
    service.begin_model_load();
    assert_eq!(service.model, ModelState::Error);
    assert!(service
        .model_error
        .as_deref()
        .is_some_and(|message| message.contains("推理线程已退出")));
}

#[test]
fn retry_only_runs_from_uninitialized_or_error() {
    let temp = tempfile::tempdir().unwrap();
    let (mut service, work_rx) = ready_busy_service(temp.path());
    service.model = ModelState::Ready;
    service.retry();
    assert_eq!(service.model, ModelState::Ready);
    service.model = ModelState::Loading;
    service.retry();
    assert_eq!(service.model, ModelState::Loading);
    assert!(matches!(
        work_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    service.model = ModelState::Error;
    service.retry();
    assert_eq!(service.model, ModelState::Loading);
    assert!(matches!(work_rx.try_recv(), Ok(Work::Load(_))));
}

#[test]
fn rollback_without_hotkey_change_restores_memory_value() {
    let temp = tempfile::tempdir().unwrap();
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.settings.hotkey = "Ctrl+Shift+F9".into();
    let detail = service.rollback_settings("Ctrl+Alt+O", "Ctrl+Shift+F9", false, "保存失败".into());
    assert_eq!(detail, "保存失败");
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    assert_eq!(service.settings.warning.as_deref(), Some("保存失败"));
}

#[test]
fn commit_settings_success_when_autostart_state_matches() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.settings.hotkey = "Ctrl+Shift+F9".into();
    service.commit_settings(
        "Ctrl+Shift+F9",
        "Ctrl+Alt+O",
        true,
        AutostartValue::Current,
        true,
    )?;
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.path().join("settings.json"))?)?;
    assert_eq!(saved["hotkey"], "Ctrl+Shift+F9");
    Ok(())
}

#[test]
fn commit_settings_file_failure_rolls_back_hotkey() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    let file_root = temp.path().join("not-a-dir");
    fs::write(&file_root, b"x")?;
    service.root = file_root;
    service.settings.hotkey = "Ctrl+Shift+F9".into();
    let error = service
        .commit_settings(
            "Ctrl+Shift+F9",
            "Ctrl+Alt+O",
            false,
            AutostartValue::Current,
            true,
        )
        .unwrap_err();
    assert!(error.contains("无法创建截图设置目录"), "{error}");
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
    Ok(())
}

#[test]
fn orphan_hotkey_failure_receipt_requeues_without_panic() {
    let temp = tempfile::tempdir().unwrap();
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.handle(Command::HotkeyReplaced(Err("无上下文回执".into())));
    assert!(service.pending_hotkey.is_none());
    assert_eq!(service.settings.hotkey, "Ctrl+Alt+O");
}

#[test]
fn attach_main_exe_validates_name_and_saves_launcher() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    let exe = temp.path().join("JchTools.exe");
    fs::write(&exe, b"fake")?;
    assert!(service.attach_main_exe("relative/JchTools.exe").is_err());
    let other = temp.path().join("other.exe");
    fs::write(&other, b"fake")?;
    assert!(service
        .attach_main_exe(other.to_str().ok_or("路径")?)
        .is_err());
    let missing = temp.path().join("JchTools.exe");
    let _ = fs::remove_file(&missing);
    // 存在性需预置：先删后建，指向缺失路径时拒绝。
    assert!(service
        .attach_main_exe(missing.to_str().ok_or("路径")?)
        .is_err());
    fs::write(&exe, b"fake")?;
    service.attach_main_exe(exe.to_str().ok_or("路径")?)?;
    assert_eq!(service.settings.main_exe.as_deref(), Some(exe.as_path()));
    let launcher: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.path().join("launcher.json"))?)?;
    assert_eq!(launcher["main_exe"].as_str(), exe.to_str());
    Ok(())
}
