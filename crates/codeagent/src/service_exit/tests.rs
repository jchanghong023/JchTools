#![allow(clippy::unwrap_used)]

use super::*;
use jchtools_foundation::app_exit::Phase;

#[test]
fn work_admission_and_drop_track_active_tasks() {
    let intake = Intake::default();
    assert!(intake.idle());
    assert!(!intake.paused());
    assert!(!intake.stopping());
    let first = intake.start(Task::Credential).unwrap();
    let second = intake.start(Task::Node).unwrap();
    let duplicate = intake.start(Task::Credential).unwrap();
    assert!(!intake.idle());
    drop(first);
    assert!(!intake.idle());
    drop(second);
    drop(duplicate);
    assert!(intake.idle());
}

#[test]
fn prepare_reports_active_labels_in_definition_order_and_pauses() {
    let intake = Intake::default();
    let _settings = intake.start(Task::Settings).unwrap();
    let _credential = intake.start(Task::Credential).unwrap();
    let _node = intake.start(Task::Node).unwrap();
    assert_eq!(
        intake.phase(Phase::Prepare),
        [
            "CodeAgent 凭据维护",
            "模型共享节点执行或验证",
            "模型共享设置更新",
        ]
    );
    assert!(intake.paused());
    assert!(intake.start(Task::Center).is_none());
    // continuation 允许已受理工作的收尾阶段继续计数。
    let _extra = intake.continuation(Task::Center);
    assert_eq!(
        intake.phase(Phase::Prepare),
        [
            "CodeAgent 凭据维护",
            "模型共享中心请求",
            "模型共享节点执行或验证",
            "模型共享设置更新",
        ]
    );
}

#[test]
fn prepare_with_no_active_work_pauses_without_labels() {
    let intake = Intake::default();
    assert!(intake.phase(Phase::Prepare).is_empty());
    assert!(intake.paused());
    assert!(intake.start(Task::Node).is_none());
}

#[test]
fn cancel_resumes_unless_stopping_and_stop_is_terminal() {
    let intake = Intake::default();
    let _work = intake.start(Task::Center).unwrap();
    let _ = intake.phase(Phase::Prepare);
    assert!(intake.phase(Phase::Cancel).is_empty());
    assert!(!intake.paused());
    assert!(!intake.stopping());
    assert!(intake.start(Task::Center).is_some());

    let _ = intake.phase(Phase::Stop);
    assert!(intake.paused());
    assert!(intake.stopping());
    assert!(intake.phase(Phase::Cancel).is_empty());
    assert!(intake.paused());
    assert!(intake.start(Task::Center).is_none());
}

#[test]
fn clones_share_the_same_state() {
    let intake = Intake::default();
    let clone = intake.clone();
    let _work = clone.start(Task::Node).unwrap();
    let _ = intake.phase(Phase::Prepare);
    assert!(clone.paused());
    assert!(!clone.idle());
}

#[test]
fn continuation_keeps_shutdown_busy_after_original_work_completes() {
    let intake = Intake::default();
    let original = intake.start(Task::Center).unwrap();
    assert_eq!(intake.phase(Phase::Prepare), ["模型共享中心请求"]);
    let recovery = intake.continuation(Task::Center);
    drop(original);
    assert_eq!(intake.phase(Phase::Prepare), ["模型共享中心请求"]);
    assert!(!intake.idle());

    intake.phase(Phase::Stop);
    assert!(intake.stopping());
    assert!(!intake.idle(), "停止接单不等于在途工作已收尾");
    assert!(intake.start(Task::Center).is_none());
    drop(recovery);
    assert!(intake.idle());
    assert!(intake.phase(Phase::Prepare).is_empty());
    intake.phase(Phase::Cancel);
    assert!(intake.start(Task::Center).is_none());
}
