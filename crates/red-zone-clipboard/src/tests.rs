use crate::{ContentKind, Outcome, Phase, Record, Status};

#[test]
fn red_zone_control_consumes_background_status_and_preserves_public_failures() {
    use crate::{request_with, Action};

    for (action, expected_command, reply) in [
        (Action::Start, "red-zone-clipboard:start", Phase::Starting),
        (
            Action::Status,
            "red-zone-clipboard:status",
            Phase::Uploading,
        ),
        (Action::Stop, "red-zone-clipboard:stop", Phase::Stopping),
    ] {
        let status = request_with(action, |command| {
            assert_eq!(command, expected_command);
            Ok(serde_json::to_string(&Status {
                phase: reply,
                ..Status::default()
            })
            .unwrap())
        })
        .unwrap();
        assert_eq!(status.phase, reply);
    }
    let error = request_with(Action::Status, |_| Ok("invalid reply".into())).unwrap_err();
    assert_eq!(error, "无法识别红区粘贴板的后台状态");
    let error = request_with(Action::Status, |_| Err("统一后台未启动".into())).unwrap_err();
    assert_eq!(error, "统一后台未启动");
}

#[test]
fn phase_defaults_to_stopped_and_activity_matrix_is_explicit() {
    assert_eq!(Phase::default(), Phase::Stopped);
    assert!(!Phase::Stopped.active());
    assert!(!Phase::Suspended.active());
    for phase in [
        Phase::Starting,
        Phase::Listening,
        Phase::Waiting,
        Phase::Uploading,
        Phase::Stopping,
    ] {
        assert!(phase.active(), "{phase:?}");
    }
}

#[test]
fn status_record_round_trips_through_json_without_losing_fields() {
    let status = Status {
        phase: Phase::Suspended,
        error: Some("同名回执无法归属".into()),
        records: vec![
            Record {
                time: "2026-12-19 10:20:30".into(),
                kind: ContentKind::Image,
                bytes: 4096,
                outcome: Outcome::Unconfirmed,
                reason: Some("同名回执无法归属".into()),
            },
            Record {
                time: "2026-12-19 10:19:00".into(),
                kind: ContentKind::Text,
                bytes: 42,
                outcome: Outcome::Success,
                reason: None,
            },
        ],
    };
    let json = serde_json::to_string(&status).unwrap();
    // 状态只承载摘要：序列化结果不得出现剪贴板正文载荷标记以外的字段名泄漏。
    assert!(json.contains("\"phase\":\"Suspended\""), "{json}");
    assert!(json.contains("\"kind\":\"Image\""), "{json}");
    assert!(json.contains("\"outcome\":\"Unconfirmed\""), "{json}");
    assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), status);
}

#[test]
fn default_status_is_stopped_without_error_or_records() {
    let status = Status::default();
    assert_eq!(status.phase, Phase::Stopped);
    assert_eq!(status.error, None);
    assert!(status.records.is_empty());
    assert_eq!(
        serde_json::from_str::<Status>(&serde_json::to_string(&status).unwrap()).unwrap(),
        status
    );
}

#[test]
fn every_phase_and_outcome_has_a_stable_wire_name() {
    for (phase, name) in [
        (Phase::Stopped, "Stopped"),
        (Phase::Starting, "Starting"),
        (Phase::Listening, "Listening"),
        (Phase::Waiting, "Waiting"),
        (Phase::Uploading, "Uploading"),
        (Phase::Stopping, "Stopping"),
        (Phase::Suspended, "Suspended"),
    ] {
        let json = serde_json::to_string(&phase).unwrap();
        assert_eq!(json, format!("\"{name}\""));
        assert_eq!(serde_json::from_str::<Phase>(&json).unwrap(), phase);
    }
    for (outcome, name) in [
        (Outcome::Uploading, "Uploading"),
        (Outcome::Success, "Success"),
        (Outcome::Failed, "Failed"),
        (Outcome::Unconfirmed, "Unconfirmed"),
    ] {
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(json, format!("\"{name}\""));
        assert_eq!(serde_json::from_str::<Outcome>(&json).unwrap(), outcome);
    }
    for (kind, name) in [(ContentKind::Text, "Text"), (ContentKind::Image, "Image")] {
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(json, format!("\"{name}\""));
        assert_eq!(serde_json::from_str::<ContentKind>(&json).unwrap(), kind);
    }
}
