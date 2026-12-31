#![allow(clippy::unwrap_used)]

use super::*;

#[test]
fn phase_labels_and_activity_cover_every_variant() {
    let cases = [
        (Phase::Stopped, "未运行", false),
        (Phase::Starting, "正在启动", true),
        (Phase::Running, "运行中", true),
        (Phase::Batching, "合并中", true),
        (Phase::Uploading, "上传中", true),
        (Phase::Retrying, "等待重试", true),
        (Phase::Stopping, "正在停止", true),
        (Phase::Busy, "本机已占用", false),
    ];
    for (phase, label, active) in cases {
        assert_eq!(phase.label(), label);
        assert_eq!(phase.active(), active);
    }
    assert_eq!(Phase::default(), Phase::Stopped);
}

#[test]
fn default_status_is_stopped_without_a_previous_run() {
    let status = Status::default();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.pid, None);
    assert_eq!(status.group_name, None);
    assert_eq!(status.pending, 0);
    assert_eq!(status.last_message, None);
    assert_eq!(status.last_upload, None);
    assert_eq!(status.error, None);
}

#[cfg(windows)]
#[test]
fn state_request_routes_actions_and_rejects_non_status_responses() {
    for (action, expected) in [
        (Action::Start, "welink-forwarding:start"),
        (Action::Stop, "welink-forwarding:stop"),
        (Action::Status, "welink-forwarding:status"),
    ] {
        let status = request_with(action, |command| {
            assert_eq!(command, expected);
            Ok(r#"{"phase":"Retrying","pid":12,"pending":4,"error":"未确认"}"#.into())
        })
        .unwrap();
        assert_eq!(status.phase, Phase::Retrying);
        assert_eq!(status.pid, Some(12));
        assert_eq!(status.pending, 4);
        assert_eq!(status.error.as_deref(), Some("未确认"));
    }
    let legacy = request_with(Action::Status, |_| Ok(
        r#"{"phase":"Retrying","pending":1,"error":"等待 WeLink 恢复","recovering_secs":60}"#.into()
    )).unwrap();
    assert!(legacy.reminder().unwrap().contains("登录 WeLink"));
    let typed = request_with(Action::Status, |_| Ok(
        r#"{"phase":"Retrying","pending":1,"cause":"Upload","error":"DB Key 只是诊断关键词","recovering_secs":60}"#.into()
    )).unwrap();
    assert!(typed.reminder().unwrap().contains("GreeneTrans"));
    assert!(!typed.reminder().unwrap().contains("DB Key"));
    assert_eq!(
        request_with(Action::Status, |_| Ok(
            r#"{"phase":"other","pending":0}"#.into()
        ))
        .unwrap_err(),
        "无法识别 WeLink 后台返回的状态"
    );
    assert_eq!(
        request_with(Action::Status, |_| Err("后台未响应".into())).unwrap_err(),
        "后台未响应"
    );
}

#[cfg(windows)]
#[test]
fn key_updates_cannot_run_without_an_exclusive_lease() {
    use jchtools_foundation::logging::new_operation_id;

    let name = format!(r"Local\JchTools-key-test-{}", new_operation_id());
    let acquire = || service::Lease::named(&name);
    let held = acquire().unwrap().unwrap();
    let result = with_key_lease(acquire, "转发忙", |_| {
        panic!("must not touch key storage")
    });
    assert_eq!(result.unwrap_err(), "转发忙");
    drop(held);
    let result = with_key_lease(acquire, "转发忙", |_| {
        assert!(
            acquire().unwrap().is_none(),
            "must hold the lease across the update"
        );
        Err("保存失败".into())
    });
    assert_eq!(result.unwrap_err(), "保存失败");
    assert!(acquire().unwrap().is_some(), "release lease after errors");
}
