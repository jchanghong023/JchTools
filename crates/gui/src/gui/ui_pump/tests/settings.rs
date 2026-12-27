use super::super::super::SnapMessage;
use super::*;
use std::sync::{atomic::AtomicBool, Arc};

fn notice(pump: &UiPump, ui: &MemoryView, line: &str) {
    dispatch(pump, ui, Event::Notice(line.into()));
}

fn error(pump: &UiPump, ui: &MemoryView, line: &str) {
    dispatch(pump, ui, Event::Error(line.into()));
}

#[test]
fn startup_snapshot_can_refresh_assets_but_cannot_release_an_inflight_operation() {
    let (pump, ui) = fixture();
    {
        let mut state = pump.state.borrow_mut();
        state.settings_generation = 3;
        state.asset_checks.snap_pending = true;
        state.asset_checks.convert_pending = [Some(1), Some(2)];
        state.asset_checks.convert_active = Some(2);
        state.convert_init_cancel = Some(Arc::new(AtomicBool::new(false)));
        state.close_after = true;
    }
    ui.set_convert_ready(true);
    ui.set_snap_ready(true);
    ui.set_convert_initializing(true);
    ui.set_convert_runtime_saving(true);
    for message in [
        "SETTINGS_LOADED|malformed",
        "SETTINGS_LOADED|2|{}",
        "SETTINGS_LOADED|3|not-json",
        "SETTINGS_READY|malformed",
        "SETTINGS_READY|2|{}",
    ] {
        notice(&pump, &ui, message);
    }
    assert!(!ui.get_settings_loaded());
    assert!(ui.get_notice_text().is_empty());
    notice(
        &pump,
        &ui,
        r#"SETTINGS_LOADED|3|{"runtime_root":"运行目录","active":"活动目录","status":"设置已加载","migration_warning":"迁移未保存","document_status":"已安装","release":"test-r1"}"#,
    );
    assert!(
        ui.get_settings_loaded()
            && ui.get_convert_initializing()
            && ui.get_convert_runtime_saving()
    );
    assert!(pump.state.borrow().close_after);
    assert!(!*ui.convert_ready.borrow() && !*ui.snap_ready.borrow());
    assert_eq!(ui.convert_runtime_dir.borrow().as_str(), "活动目录");
    assert_eq!(ui.settings_status.borrow().as_str(), "迁移未保存");
    assert_eq!(ui.settings_release.borrow().as_str(), "test-r1");
    assert_eq!(ui.settings_audio_model_status.borrow().as_str(), "未下载");
    assert_eq!(ui.settings_document_status.borrow().as_str(), "已安装");
    assert_eq!(pump.state.borrow().asset_checks.convert_pending, [None; 2]);
    assert_eq!(pump.state.borrow().snap_generation, 1);
    assert_eq!(effects(&ui), [Effect::RestoreSettings]);

    ui.set_convert_ready(true);
    ui.set_snap_ready(true);
    notice(
        &pump,
        &ui,
        r#"SETTINGS_READY|3|{"runtime_root":"运行目录","active":"活动目录"}"#,
    );
    assert!(!ui.get_convert_initializing() && !ui.get_convert_runtime_saving());
    assert!(pump.state.borrow().convert_init_cancel.is_none());
    assert!(*ui.convert_ready.borrow() && *ui.snap_ready.borrow());
    assert_eq!(effects(&ui), [Effect::RestoreSettings, Effect::Quit]);
}

#[test]
fn replacing_runtime_directory_rejects_readiness_from_previous_directory() {
    let (pump, ui) = fixture();
    notice(
        &pump,
        &ui,
        r#"SETTINGS_LOADED|0|{"runtime_root":"旧运行目录","active":"旧运行目录"}"#,
    );
    let (old_converter, old_snap) = {
        let mut state = pump.state.borrow_mut();
        let generation = state.convert_readiness_generation;
        state.asset_checks.convert_pending[0] = Some(generation);
        state.asset_checks.convert_active = Some(generation);
        state.asset_checks.snap_pending = true;
        (generation, state.snap_generation)
    };
    notice(
        &pump,
        &ui,
        r#"SETTINGS_READY|0|{"runtime_root":"新运行目录","active":"新运行目录"}"#,
    );
    assert_eq!(ui.convert_runtime_dir.borrow().as_str(), "新运行目录");

    let snapshot_readiness = |generation| {
        pump.state
            .borrow()
            .snap_sender
            .send(SnapMessage::Readiness(generation, Ok(())))
            .unwrap();
        pump.apply_snap_messages(&ui);
    };
    dispatch(
        &pump,
        &ui,
        Event::Status(format!("CONVERTER_READINESS|{old_converter}|1|")),
    );
    assert!(!*ui.convert_ready.borrow(), "旧目录的文档组件就绪不能沿用");
    snapshot_readiness(old_snap);
    assert!(!*ui.snap_ready.borrow(), "旧目录的截图组件就绪不能沿用");

    let (current_converter, current_snap) = {
        let state = pump.state.borrow();
        (state.convert_readiness_generation, state.snap_generation)
    };
    dispatch(
        &pump,
        &ui,
        Event::Status(format!("CONVERTER_READINESS|{current_converter}|1|")),
    );
    snapshot_readiness(current_snap);
    assert!(*ui.convert_ready.borrow() && *ui.snap_ready.borrow());
}

#[test]
fn setup_progress_ignores_wrong_generation_and_stale_feature_replies() {
    let (pump, ui) = fixture();
    pump.state.borrow_mut().settings_generation = 4;
    for event in [
        "SETTINGS_PROGRESS|bad",
        "SETTINGS_PROGRESS|3|旧进度",
        "SETTINGS_PROGRESS|4|校验中|第 2 组",
    ] {
        dispatch(&pump, &ui, Event::Status(event.into()));
    }
    assert_eq!(ui.settings_status.borrow().as_str(), "校验中|第 2 组");
    ui.set_settings_loaded(true);
    dispatch(&pump, &ui, Event::Status("SETTINGS_PROGRESS|4|迟到".into()));
    assert_eq!(ui.settings_status.borrow().as_str(), "校验中|第 2 组");
    ui.set_convert_initializing(true);
    dispatch(
        &pump,
        &ui,
        Event::Status("SETTINGS_PROGRESS|4|安装中".into()),
    );
    assert_eq!(ui.settings_status.borrow().as_str(), "安装中");

    for message in [
        "SETTINGS_FEATURES|bad",
        "SETTINGS_FEATURES|4|bad-json",
        "SETTINGS_FEATURES|3|{}",
    ] {
        notice(&pump, &ui, message);
    }
    assert!(!pump.state.borrow().asset_checks.features_requested);
    assert!(ui.get_notice_text().is_empty());
    notice(
        &pump,
        &ui,
        r#"SETTINGS_FEATURES|4|{"media_status":"可用","snapshot_status":"待修复","ffmpeg_status":"可用","audio_model_status":"可用"}"#,
    );
    assert_eq!(ui.settings_snapshot_status.borrow().as_str(), "待修复");
    assert_eq!(ui.settings_media_status.borrow().as_str(), "可用");
    assert_eq!(ui.settings_ffmpeg_status.borrow().as_str(), "可用");
    assert_eq!(ui.settings_audio_model_status.borrow().as_str(), "可用");
    error(&pump, &ui, "SETTINGS_FEATURES_ERR|3|过期错误");
    assert!(pump.state.borrow().asset_checks.features_requested);
    error(&pump, &ui, "SETTINGS_FEATURES_ERR|4|资产扫描失败");
    assert!(!pump.state.borrow().asset_checks.features_requested);
    assert_eq!(ui.settings_status.borrow().as_str(), "资产扫描失败");

    notice(&pump, &ui, "SETTINGS_MIGRATION_FINISHED");
    assert_eq!(effects(&ui), [Effect::MigrationFinished]);
}

#[test]
fn setup_error_preserves_quit_until_other_operations_are_idle() {
    let (pump, ui) = fixture();
    pump.state.borrow_mut().settings_generation = 4;
    for message in [
        "SETTINGS_LOAD_ERR|bad",
        "SETTINGS_LOAD_ERR|3|旧错误",
        "SETTINGS_ERROR|bad",
        "SETTINGS_ERROR|3|旧错误",
        "SETTINGS_FEATURES_ERR|bad",
    ] {
        error(&pump, &ui, message);
    }
    assert!(ui.error_text.borrow().is_empty());
    assert!(ui.settings_status.borrow().is_empty());
    error(&pump, &ui, "SETTINGS_LOAD_ERR|4|载入中断");
    assert!(*ui.settings_load_failed.borrow());
    assert_eq!(ui.settings_status.borrow().as_str(), "载入中断");
    assert_eq!(effects(&ui), [Effect::RestoreSettings]);

    ui.set_convert_initializing(true);
    ui.set_convert_runtime_saving(true);
    ui.set_snap_initializing(true);
    pump.state.borrow_mut().close_after = true;
    error(&pump, &ui, "SETTINGS_ERROR|4|初始化失败");
    assert_eq!(ui.settings_status.borrow().as_str(), "初始化失败");
    assert!(*ui.settings_audio_failed.borrow());
    assert!(!ui.get_convert_initializing() && !ui.get_convert_runtime_saving());
    assert_eq!(effects(&ui), [Effect::RestoreSettings]);
    assert!(pump.state.borrow().close_after);

    ui.set_snap_initializing(false);
    error(&pump, &ui, "SETTINGS_ERROR|4|保存失败");
    assert_eq!(effects(&ui), [Effect::RestoreSettings, Effect::Quit]);
    assert!(!pump.state.borrow().close_after);
}

#[test]
fn missing_runtime_location_shows_repair_hint_and_new_snapshot_replaces_it() {
    let (pump, ui) = fixture();
    notice(&pump, &ui, "SETTINGS_LOADED|0|{}");
    assert!(ui.get_settings_loaded());
    assert!(!*ui.convert_runtime_confirmed.borrow());
    assert!(ui
        .settings_status
        .borrow()
        .contains("请使用安装包修复或重装"));
    assert_eq!(effects(&ui), [Effect::RestoreSettings]);

    error(&pump, &ui, "SETTINGS_LOAD_ERR|0|后台复查失败");
    assert!(ui.get_settings_loaded());
    assert!(!*ui.settings_load_failed.borrow());
    assert_eq!(ui.settings_status.borrow().as_str(), "后台复查失败");
    assert_eq!(effects(&ui), [Effect::RestoreSettings]);

    notice(
        &pump,
        &ui,
        r#"SETTINGS_READY|0|{"active":"重新识别的运行目录"}"#,
    );
    assert!(*ui.convert_runtime_confirmed.borrow());
    assert_eq!(
        ui.convert_runtime_dir.borrow().as_str(),
        "重新识别的运行目录"
    );
    assert!(ui.settings_status.borrow().is_empty());
}
