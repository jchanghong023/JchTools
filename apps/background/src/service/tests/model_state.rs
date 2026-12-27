//! 模型状态机回归：取消、超时、进程退出与资产失效对模型和重试入口的影响。

use super::*;
use crate::service::CopyState;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use std::time::Instant;

// 覆盖 XB-08/O-19（E-3 回归）：取消走「终止进程」路径后，推理连接已死亡，
// 服务必须在取消结束的同一时刻触发后台重载（置回加载中并发 Work::Load），
// 让取消后的下一次截图按 O-13「加载中允许截图」等待模型，而不是把新请求
// 排在已被放弃的旧请求之后。
#[test]
fn cancelled_recognition_triggers_model_reload() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work_rx) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::Cancelled),
        (0, 0, 20, 20),
    ));
    assert_eq!(
        service.phase,
        ActivityPhase::Idle,
        "取消后当前任务应立即结束"
    );
    assert_eq!(
        service.model,
        ModelState::Loading,
        "取消终止子进程后必须触发重载（XB-08：旧连接已死，O-13：重载排队）"
    );
    assert_eq!(status_of(&service)["model"], "loading");
    assert!(
        matches!(
            work_rx.recv_timeout(Duration::from_secs(1)),
            Ok(Work::Load(_))
        ),
        "应向推理线程发出 Work::Load 重新 spawn 子进程"
    );
    Ok(())
}

// 覆盖 O-13/O-20/O-30：单次推理错误只结束该任务，已预热的模型仍供下次截图。
#[test]
fn inference_failure_does_not_unload_ready_model() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::Backend("一次性推理错误".into())),
        (0, 0, 20, 20),
    ));
    assert_eq!(service.model, ModelState::Ready);
    assert!(service.model_error.is_none());
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert_eq!(status_of(&service)["model"], "ready");
    assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn asset_invalid_downgrades_ready_model_and_reenables_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::ModelFailure("模型资产失效".into())),
        (0, 0, 20, 20),
    ));
    assert_eq!(service.model, ModelState::Error);
    assert!(service.model_error.is_some());
    assert_eq!(service.phase, ActivityPhase::Idle);
    service.handle(Command::RetryModel);
    assert_eq!(service.model, ModelState::Loading);
    Ok(())
}

#[test]
fn communication_failure_downgrades_ready_model_and_reenables_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::Communication("共享代理响应线程退出".into())),
        (0, 0, 20, 20),
    ));
    assert_eq!(service.model, ModelState::Error);
    assert!(service.model_error.is_some());
    service.handle(Command::RetryModel);
    assert_eq!(service.model, ModelState::Loading);
    Ok(())
}

#[test]
fn cancelled_image_arriving_late_does_not_start_recognition(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work_rx) = ready_busy_service(temp.path());
    service.cancel.store(true, Ordering::Release);
    let image = crate::capture_win::BgrImage::from_vec(8, 8, vec![0; 8 * 8 * 3])
        .map_err(std::io::Error::other)?;
    service.handle(Command::Image(image, (0, 0, 8, 8)));
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert!(matches!(work_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

// 覆盖 O-13：未配置与失败的加载结果分别映射到未初始化与错误状态，
// 两者都保留各自的界面入口（初始化 / 重试），不冒称就绪。
#[test]
fn load_failures_map_to_distinct_model_states() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work, _commands) = crate::service::service_fixture(temp.path());
    service.handle(Command::ModelLoaded(Err(
        super::LoadFailure::NotConfigured("推理组件未配置".into()),
    )));
    assert_eq!(service.model, ModelState::Uninitialized);
    assert!(service
        .model_error
        .as_deref()
        .is_some_and(|reason| reason.contains("推理组件未配置")));

    // 重试入口把状态置回加载中（Work::Load 保留在通道里由真实线程消费）。
    service.handle(Command::RetryModel);
    assert_eq!(service.model, ModelState::Loading);
    service.handle(Command::ModelLoaded(Err(super::LoadFailure::Failed(
        "推理组件不完整：缺少 models/snapshot-ocr/rec.onnx".into(),
    ))));
    assert_eq!(service.model, ModelState::Error);
    assert_eq!(status_of(&service)["model"], "error");
    Ok(())
}

// 覆盖 O-13/O-30（E-2 回归）：识别中推理子进程退出属于连接死亡，必须把
// 模型从就绪降级为错误并保留重试入口；对照用例
// inference_failure_does_not_unload_ready_model 证明单次 Backend 失败不降级，
// 两个分类不得互相吞并。
#[test]
fn process_exit_downgrades_ready_model_and_reenables_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::ProcessExited(
            "推理子进程已退出（退出码 3）".into(),
        )),
        (0, 0, 20, 20),
    ));
    assert_eq!(
        service.model,
        ModelState::Error,
        "子进程死亡后模型必须降级，不得继续冒称就绪"
    );
    assert!(service
        .model_error
        .as_deref()
        .is_some_and(|reason| reason.contains("推理子进程已退出")));
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert_eq!(status_of(&service)["model"], "error");
    // Error 状态下重试入口恢复可用（O-13）：retry 把状态置回加载中。
    service.handle(Command::RetryModel);
    assert_eq!(service.model, ModelState::Loading);
    Ok(())
}

// 覆盖 O-13/O-30（修复2回归，服务侧）：识别超时是连接级故障，模型从就绪
// 降级为错误并保留重试入口；与用户取消（自动后台重载）区分——超时不得
// 自动发 Work::Load 循环重试挂起的推理环境。
#[test]
fn recognition_timeout_downgrades_model_and_reenables_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work_rx) = ready_busy_service(temp.path());
    service.handle(Command::OcrFinished(
        Err(OcrError::TimedOut(
            "当前截图识别超时；共享引擎及其他功能保持运行".into(),
        )),
        (0, 0, 20, 20),
    ));
    assert_eq!(
        service.phase,
        ActivityPhase::Idle,
        "超时后当前任务应立即结束"
    );
    assert_eq!(
        service.model,
        ModelState::Error,
        "超时是故障：模型必须降级为错误，不得冒称就绪"
    );
    assert!(service
        .model_error
        .as_deref()
        .is_some_and(|reason| reason.contains("识别超时")));
    assert_eq!(status_of(&service)["model"], "error");
    // 与取消的自动重载区分：超时不自动发 Work::Load（对照用例
    // cancelled_recognition_triggers_model_reload 断言取消会发）。
    assert!(
        matches!(work_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "超时不得自动触发后台重载（故障降级，非用户意图）"
    );
    // Error 状态下重试入口恢复可用（O-13）：retry 把状态置回加载中。
    service.handle(Command::RetryModel);
    assert_eq!(service.model, ModelState::Loading);
    Ok(())
}

#[test]
fn image_copy_dispatch_bypasses_every_model_state() -> Result<(), Box<dyn std::error::Error>> {
    // 图片复制图片在 handle_image 首行分流，不查模型状态。退出在途时
    // 已在分流后取消收尾（不建进度窗、不起编码线程、不写剪贴板），
    // 四种模型状态下终态一致：Idle、模型不变、无派发。
    let temp = tempfile::tempdir()?;
    for model in [
        ModelState::Uninitialized,
        ModelState::Loading,
        ModelState::Error,
        ModelState::Ready,
    ] {
        let (mut service, work_rx) = ready_busy_service(temp.path());
        service.model = model;
        service.phase = ActivityPhase::Selecting;
        service.exit_preparing = true;
        service.exit_pending = Some(Instant::now());
        let state = Arc::new(std::sync::Mutex::new(CopyState::Active));
        service.copy_task = Some(CopyTask {
            generation: 9,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            sequence: 0,
            state: Arc::clone(&state),
        });
        let image = crate::capture_win::BgrImage::from_vec(8, 8, vec![0; 8 * 8 * 3])
            .map_err(std::io::Error::other)?;
        service.handle(Command::Image(image, (0, 0, 8, 8)));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert_eq!(service.model, model);
        assert!(service.pending_image.is_none());
        assert!(service.copy_task.is_none());
        assert!(service.copy_jobs.is_empty());
        assert!(matches!(
            *state.lock().map_err(|_| "状态锁损坏")?,
            CopyState::Cancelled
        ));
        assert!(matches!(work_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
    Ok(())
}

#[test]
fn late_image_while_idle_is_dropped_without_dispatch() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work_rx) = ready_busy_service(temp.path());
    service.phase = ActivityPhase::Idle;
    let image = crate::capture_win::BgrImage::from_vec(8, 8, vec![0; 8 * 8 * 3])
        .map_err(std::io::Error::other)?;
    service.handle(Command::Image(image, (0, 0, 8, 8)));
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert!(matches!(work_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn cancelled_copy_image_ends_task_without_publishing() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    let state = Arc::new(std::sync::Mutex::new(CopyState::Active));
    service.phase = ActivityPhase::Selecting;
    service.copy_task = Some(CopyTask {
        generation: 3,
        max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
        sequence: 0,
        state: Arc::clone(&state),
    });
    service.cancel.store(true, Ordering::Release);
    let image = crate::capture_win::BgrImage::from_vec(8, 8, vec![0; 8 * 8 * 3])
        .map_err(std::io::Error::other)?;
    service.handle(Command::Image(image, (0, 0, 8, 8)));
    assert_eq!(service.phase, ActivityPhase::Idle);
    assert!(service.copy_task.is_none());
    assert!(matches!(
        *state.lock().map_err(|_| "状态锁损坏")?,
        CopyState::Cancelled
    ));
    Ok(())
}

#[test]
fn end_task_preserves_published_copy_state() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    let state = Arc::new(std::sync::Mutex::new(CopyState::Published));
    service.phase = ActivityPhase::Copying;
    service.copy_task = Some(CopyTask {
        generation: 4,
        max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
        sequence: 0,
        state: Arc::clone(&state),
    });
    service.end_task("success", "clipboard");
    assert!(
        matches!(
            *state.lock().map_err(|_| "状态锁损坏")?,
            CopyState::Published
        ),
        "已发布的复制不得被终态收尾改回取消"
    );
    assert_eq!(service.phase, ActivityPhase::Idle);
    Ok(())
}

#[test]
fn finish_task_takes_diagnostic_context_once() {
    let temp = tempfile::tempdir().unwrap();
    let (mut service, _work_rx) = ready_busy_service(temp.path());
    service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
    service.finish_task("failed", "infer");
    assert!(service.diagnostic_task.is_none());
    service.finish_task("success", "infer");
    assert!(service.diagnostic_task.is_none());
}

#[test]
fn ocr_error_display_and_diagnostic_kind_cover_all_classifications() {
    assert_eq!(OcrError::Cancelled.to_string(), "用户取消识别");
    for (error, message) in [
        (OcrError::TimedOut("t".into()), "t"),
        (OcrError::ProcessExited("p".into()), "p"),
        (OcrError::Backend("b".into()), "b"),
        (OcrError::Communication("c".into()), "c"),
        (OcrError::ModelFailure("m".into()), "m"),
    ] {
        assert_eq!(error.to_string(), message);
    }
    assert_eq!(OcrError::Cancelled.diagnostic_kind(), "cancelled");
    assert_eq!(OcrError::TimedOut("t".into()).diagnostic_kind(), "timeout");
    assert_eq!(
        OcrError::ProcessExited("p".into()).diagnostic_kind(),
        "process_exited"
    );
    assert_eq!(OcrError::Backend("b".into()).diagnostic_kind(), "backend");
    assert_eq!(
        OcrError::Communication("c".into()).diagnostic_kind(),
        "communication"
    );
    assert_eq!(
        OcrError::ModelFailure("m".into()).diagnostic_kind(),
        "asset_invalid"
    );
}

#[test]
fn load_failure_message_and_model_state_strings() {
    assert_eq!(LoadFailure::NotConfigured("n".into()).message(), "n");
    assert_eq!(LoadFailure::Failed("f".into()).message(), "f");
    assert_eq!(ModelState::Uninitialized.as_str(), "uninitialized");
    assert_eq!(ModelState::Loading.as_str(), "loading");
    assert_eq!(ModelState::Ready.as_str(), "ready");
    assert_eq!(ModelState::Error.as_str(), "error");
}

#[test]
fn cancelled_copy_receipt_cannot_finish_new_task() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let (mut service, work_rx) = ready_busy_service(temp.path());
    let state = Arc::new(std::sync::Mutex::new(CopyState::Active));
    service.phase = ActivityPhase::Copying;
    service.copy_task = Some(CopyTask {
        generation: 1,
        max_image_bytes: 200_000,
        sequence: 0,
        state: Arc::clone(&state),
    });
    service.copy_jobs.insert(1);
    service.cancel_recognition();
    assert!(matches!(
        *state.lock().map_err(|_| "取消状态锁损坏")?,
        CopyState::Cancelled
    ));
    assert_eq!(service.phase, ActivityPhase::Idle);
    service.phase = ActivityPhase::Selecting;
    let next_state = Arc::new(std::sync::Mutex::new(CopyState::Active));
    service.copy_task = Some(CopyTask {
        generation: 2,
        max_image_bytes: 300_000,
        sequence: 0,
        state: Arc::clone(&next_state),
    });
    service.handle(Command::CopyFinished(1, Ok(100_000)));
    assert_eq!(status_of(&service)["task"], "selecting_copy");
    assert_eq!(
        service.copy_task.as_ref().map(|task| task.generation),
        Some(2)
    );
    assert!(matches!(
        *next_state.lock().map_err(|_| "新任务状态锁损坏")?,
        CopyState::Active
    ));
    assert!(service.copy_jobs.is_empty());
    assert!(matches!(work_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}
