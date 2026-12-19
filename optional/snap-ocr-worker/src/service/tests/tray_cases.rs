//! 退出编排与托盘故障终态回归：状态机由直投递 Command 驱动，
//! 托盘句柄使用内存队列替身，不创建窗口、
//! 不注册热键、不访问注册表（状态经 status_of 注入 Absent）。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::service::CopyState;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn unified_exit_preflight_blocks_intake_but_cancel_keeps_current_task(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    service.exit_preparing = true;

    assert_eq!(
        service.pipe(&serde_json::json!({"command":"copy-capture"}))["ok"],
        false
    );
    service.handle(Command::ExitCoordinated(Ok(None)));
    assert_eq!(status_of(&service)["task"], "recognizing");
    assert!(!service.cancel.load(Ordering::Acquire));
    assert!(!service.intake_paused());
    assert!(matches!(work.try_recv()?, Work::ResumeKeepalive));
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn exit_wait_cancels_unpublished_copy_and_defers_stop_until_idle(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    service.exit_preparing = true;
    service.phase = ActivityPhase::Copying;
    let copy_state = Arc::new(std::sync::Mutex::new(CopyState::Active));
    service.copy_task = Some(CopyTask {
        generation: 1,
        max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
        sequence: 0,
        state: Arc::clone(&copy_state),
    });
    service.copy_jobs.insert(1);

    let (ready, received) = mpsc::sync_channel(1);
    service.handle(Command::ExitWaiting(ready, false));
    received.try_recv()?;
    assert_eq!(
        *copy_state.lock().map_err(|_| "复制状态锁已中毒")?,
        CopyState::Cancelled,
        "确认退出后，未发布的图片不得再写入剪贴板"
    );
    assert!(service.exit_pending.is_some());
    service.handle(Command::CopyFinished(1, Err("复制已取消".into())));
    assert_eq!(status_of(&service)["task"], "idle");
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    // 模拟已经超过 10 秒，但仍无退出许可：不得强制退出。
    service.exit_pending = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(11))
            .ok_or("无法设置退出超时")?,
    );
    service.phase = ActivityPhase::Processing;
    assert!(!service.can_force_exit());
    service.phase = ActivityPhase::Idle;
    assert!(!service.can_force_exit(), "无退出许可时不得强制退出");

    service.handle(Command::ExitCoordinated(Ok(None)));
    assert!(!service.intake_paused(), "退出取消后进料恢复");
    assert!(matches!(work.try_recv()?, Work::ResumeKeepalive));
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn stop_worker_only_fires_once_idle_and_past_update_grace() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    // 无 exit_pending：不发。
    service.stop_worker();
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    // 更新退出 2 秒宽限内：不发。
    service.exit_for_update = true;
    service.exit_pending = Some(Instant::now());
    service.stop_worker();
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    // 宽限后仍须 Idle 且模型非 Loading，但 Job 集合非空时继续等待。
    service.exit_pending = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(3))
            .ok_or("时钟")?,
    );
    service.copy_jobs.insert(7);
    service.stop_worker();
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    service.copy_jobs.remove(&7);
    service.stop_worker();
    assert!(matches!(work.try_recv()?, Work::StopAfterUpdateHandoff));
    // 已发送：重复调用不重发。
    service.stop_worker();
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn dead_tray_trigger_failure_ends_capture_task_immediately(
) -> Result<(), Box<dyn std::error::Error>> {
    // 死队列托盘投递必然失败：截图请求未交付即终态，
    // 不占用任务、不残留诊断上下文。
    let temp = tempfile::tempdir()?;
    let (mut service, _work) = ready_busy_service(temp.path());
    service.tray = tray::TrayHandle::dead_for_test();
    service.phase = ActivityPhase::Idle;
    service.old_result_visible = true;
    service.handle(Command::CaptureRequested);
    assert_eq!(status_of(&service)["task"], "idle");
    assert!(service.diagnostic_task.is_none());
    assert!(!service.old_result_visible, "失败终态恢复旧结果可见性");
    Ok(())
}

#[test]
fn tray_stopped_during_selection_fails_capture_but_not_inference(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work) = ready_busy_service(temp.path());
    // 框选阶段托盘死亡：未交付的截图以失败终态结束。
    service.phase = ActivityPhase::Selecting;
    service.handle(Command::TrayStopped);
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert_eq!(
        service.settings.warning.as_deref(),
        Some("托盘服务已退出，截图暂不可用")
    );
    // 已交付推理阶段的托盘死亡不得伪造推理终态。
    service.phase = ActivityPhase::Processing;
    service.handle(Command::TrayStopped);
    assert_eq!(service.phase, ActivityPhase::Processing);
    assert_eq!(
        status_of(&service)["task"],
        "recognizing",
        "托盘故障不能伪造推理终态"
    );
    service.handle(Command::OcrFinished(Ok(None), (0, 0, 8, 8)));
    assert_eq!(status_of(&service)["task"], "idle");
    Ok(())
}

#[test]
fn pipe_dispatch_covers_ping_unknown_and_missing_fields() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let (mut service, _work) = ready_busy_service(temp.path());
    let ping = service.pipe_with_autostart(
        &serde_json::json!({
            "command": "ping", "gui_pid": 4242, "gui_busy": true
        }),
        Some(&Ok(AutostartValue::Absent)),
    );
    assert_eq!(ping["ok"], true);
    assert_eq!(service.gui_tasks.get(&4242), Some(&true));
    assert_eq!(
        service.pipe_with_autostart(
            &serde_json::json!({"command": "get-state"}),
            Some(&Ok(AutostartValue::Absent)),
        )["ok"],
        true
    );
    let unknown = service.pipe(&serde_json::json!({"command": "nope"}));
    assert_eq!(unknown["ok"], false);
    assert!(unknown["error"]
        .as_str()
        .is_some_and(|error| error.contains("未知")));
    let no_command = service.pipe(&serde_json::json!({}));
    assert_eq!(no_command["ok"], false);
    let bad_save = service.pipe(&serde_json::json!({
        "command": "save-settings", "hotkey": "Ctrl+Alt+O"
    }));
    assert_eq!(bad_save["ok"], false);
    assert!(bad_save["error"]
        .as_str()
        .is_some_and(|error| error.contains("缺少有效快捷键")));
    let no_updates = service.pipe(&serde_json::json!({"command": "check-updates"}));
    assert_eq!(no_updates["ok"], false);
    Ok(())
}

#[test]
fn capture_request_while_busy_only_notices() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    // fixture 处于 Processing：再次请求截图只提示，不重复派发。
    service.handle(Command::CaptureRequested);
    assert_eq!(service.phase, ActivityPhase::Processing);
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn maintenance_refused_while_busy() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work) = ready_busy_service(temp.path());
    let (reply, waiting) = mpsc::sync_channel(1);
    service.handle(Command::Maintenance(reply));
    let error = waiting.recv_timeout(Duration::from_secs(5))?;
    assert!(error.is_err());
    Ok(())
}

#[test]
fn update_handoff_refuses_busy_screenshot_without_cancelling_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    let (send, reply) = mpsc::sync_channel(1);
    service.handle(Command::Pipe(
        serde_json::json!({"command": "shutdown-for-update"}),
        send,
        tracing::Span::none(),
    ));
    assert_eq!(reply.try_recv()?["ok"], false);
    assert_eq!(service.phase, ActivityPhase::Processing);
    assert!(service.exit_pending.is_none());
    assert!(!service.cancel.load(Ordering::Acquire));
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}
