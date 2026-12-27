use super::{clear_clock, fresh, sample, set_clock, B};
use crate::{store, Form, Phase, Result, Room, Task};
use chrono::{NaiveDate, Timelike};
use serde_json::json;

fn prepare_err(f: &mut Form, at: i64) -> String {
    match f.prepare(at) {
        Ok(_) => panic!("expected prepare error"),
        Err(e) => e.into(),
    }
}

#[test]
fn clock_parsing() {
    assert_eq!(crate::clock("9").unwrap().to_string(), "09:00:00");
    assert_eq!(crate::clock(" 9:5 ").unwrap().to_string(), "09:05:00");
    assert_eq!(crate::clock("14:30").unwrap().to_string(), "14:30:00");
    assert_eq!(crate::clock("0:0").unwrap().to_string(), "00:00:00");
    for bad in [
        "", ":", "9:", ":30", "24:00", "9:60", "abc", "9:5:1", "-1:00",
    ] {
        assert!(crate::clock(bad).is_none(), "expected error for {bad:?}");
    }
}

#[test]
fn form_prepare_normalizes() -> Result<()> {
    let mut f = sample();
    f.keyword = " U8 ".into();
    f.from = "9".into();
    f.to = "16:30".into();
    f.topic = "  ".into();
    let (start, duration) = f.prepare(B)?;
    assert_eq!(f.keyword, "U8");
    assert_eq!(f.from, "09:00");
    assert_eq!(f.to, "16:30");
    assert_eq!(f.topic, "1/2 09:00-16:30 预定");
    assert_eq!(duration, 450);
    assert!(start > B);

    let mut kept = sample();
    kept.topic = " 我的会 ".into();
    kept.prepare(B)?;
    assert_eq!(kept.topic, " 我的会 ");
    Ok(())
}

#[test]
fn form_prepare_rejects() -> Result<()> {
    let cases: Vec<(Box<dyn Fn(&mut Form)>, &str)> = vec![
        (Box::new(|f| f.keyword = "  ".into()), "请填写会议地点"),
        (Box::new(|f| f.capacity = 0), "最少人数须为正整数"),
        (Box::new(|f| f.interval = 0), "轮询间隔须为正整数"),
        (
            Box::new(|f| f.selection = Some(std::collections::BTreeSet::new())),
            "请至少选择一间会议室",
        ),
        (Box::new(|f| f.date = "2030-13-01".into()), "会议日期无效"),
        (Box::new(|f| f.date = "2030/01/02".into()), "会议日期无效"),
        (Box::new(|f| f.from = "25:00".into()), "开始时间请填写"),
        (Box::new(|f| f.to = "abc".into()), "结束时间请填写"),
        (
            Box::new(|f| {
                f.from = "16:00".into();
                f.to = "14:30".into();
            }),
            "结束时间须晚于当天的开始时间",
        ),
    ];
    for (apply, expected) in cases {
        let mut f = sample();
        apply(&mut f);
        let e = prepare_err(&mut f, B);
        assert!(e.contains(expected), "{e} should contain {expected}");
    }
    let mut past = sample();
    let e = prepare_err(&mut past, B + 86_400_000);
    assert!(e.contains("会议开始时间已到"), "{e}");
    Ok(())
}

#[test]
fn preparing_at_the_start_boundary_returns_a_field_error_without_normalizing_times() {
    let mut f = sample();
    f.from = " 9:0 ".into();
    let at = NaiveDate::from_ymd_opt(2030, 1, 2)
        .unwrap()
        .and_hms_opt(1, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    let Err(crate::StartError::Schedule(errors)) = f.prepare(at) else {
        panic!("会议开始时刻已到，启动必须被拒绝");
    };
    assert_eq!(errors.start_time, "会议开始时间已到，请重新选择");
    assert!(errors.date.is_empty() && errors.end_time.is_empty());
    assert_eq!(f.from, " 9:0 ");
}

#[test]
fn period_room_key_and_phase() {
    assert_eq!(
        Form {
            interval: 5,
            minutes: true,
            ..Form::default()
        }
        .period(),
        300_000
    );
    assert_eq!(
        Form {
            interval: 5,
            minutes: false,
            ..Form::default()
        }
        .period(),
        5000
    );
    let base = Room {
        id: json!("17"),
        name: "A".into(),
        capacity: 10,
        advance: None,
        limit: None,
    };
    assert_eq!(base.key(), "17");
    let mut numeric = base.clone();
    numeric.id = json!(17);
    assert_eq!(numeric.key(), "17");
    let mut boolean = base;
    boolean.id = json!(true);
    assert_eq!(boolean.key(), "true");

    for phase in [
        Phase::Waiting,
        Phase::Running,
        Phase::Stopping,
        Phase::Review,
    ] {
        assert!(phase.active(), "{phase:?} should be active");
    }
    for phase in [
        Phase::Idle,
        Phase::Stopped,
        Phase::Expired,
        Phase::Failed,
        Phase::Success,
        Phase::Confirmed,
        Phase::Rejected,
    ] {
        assert!(!phase.active(), "{phase:?} should be inactive");
    }
    assert_eq!(Phase::default(), Phase::Idle);
}

#[test]
fn task_log_and_finish() {
    set_clock(B);
    let mut t = Task::default();
    t.log("a\r\nb\nc");
    assert!(t.logs[0].ends_with("a  b c"), "{}", t.logs[0]);
    let long = format!("{}tail", "x".repeat(500));
    t.log(&long);
    assert!(!t.logs[0].contains("tail"));
    assert!(t.logs[0].ends_with(&"x".repeat(400)));
    t.pending = Some("k".into());
    t.next = 123;
    t.finish(Phase::Success, "done");
    assert_eq!(t.pending, None);
    assert_eq!(t.phase, Phase::Success);
    assert_eq!(t.next, 0);
    assert_eq!(t.message, "done");
    assert!(t.logs[0].ends_with("done"));
}

#[test]
fn task_schedule_boundaries_and_messages() -> Result<()> {
    let at = chrono::DateTime::parse_from_rfc3339("2030-01-01T10:32:17+08:00")
        .map_err(|e| e.to_string())?
        .timestamp_millis();
    let mut t = store::create(sample(), at, "a", "guest")?;
    assert_eq!(t.form.topic, "1/2 14:30-16:00 预定");
    assert_eq!(t.duration, 90);
    assert_eq!(crate::time(t.next), "01/01 10:35:00");
    let boundary = t.next;
    t.schedule(boundary + 2000, boundary + 362_000);
    assert_eq!(crate::time(t.next), "01/01 10:45:00");
    t.schedule(boundary + 3000, 0);
    assert_eq!(crate::time(t.next), "01/01 10:45:00");
    let mut t = store::create(sample(), at, "a", "guest")?;
    t.last = boundary;
    t.schedule(at, 0);
    assert_eq!(crate::time(t.next), "01/01 10:40:00");
    t.form.interval = 7;
    t.schedule(t.anchor + 1435 * 60000, 0);
    assert_eq!(crate::time(t.next), "01/02 00:02:00");
    t.form.interval = 30;
    t.form.minutes = false;
    t.last = at;
    t.schedule(at, 0);
    assert_eq!(crate::time(t.next), "01/01 10:32:30");

    // 有待核实提交时，计划消息改为下次核实时间。
    let mut pending = store::create(sample(), at, "a", "guest")?;
    pending.pending = Some("k".into());
    pending.schedule(at, 0);
    assert!(
        pending.message.starts_with("下次核实 "),
        "{}",
        pending.message
    );
    // 下一次轮询已越过开始时间时，不再安排提交。
    let mut closing = store::create(sample(), at, "a", "guest")?;
    closing.start = closing.next;
    closing.schedule(at, 0);
    assert_eq!(closing.message, "等待截止，会议开始前已无轮询时刻");
    assert_eq!(closing.phase, Phase::Waiting);
    Ok(())
}

#[test]
fn task_wake_at_and_summary() -> Result<()> {
    let at = B;
    let mut t = store::create(sample(), at, "a", "guest")?;
    // 立即首轮：唤醒不早于下一次允许时间。
    t.form.immediate = true;
    t.rounds = 0;
    t.next = 1000;
    t.limited_until = 2000;
    assert!(t.immediate());
    assert_eq!(t.wake_at(), 2000);
    // 已有待核实提交同样遵循限流下限。
    t.form.immediate = false;
    t.pending = Some("k".into());
    assert_eq!(t.wake_at(), 2000);
    t.limited_until = 0;
    assert_eq!(t.wake_at(), 1000);
    // 目标已到开始窗口：直接在开始前唤醒。
    t.pending = None;
    t.start = 5000;
    t.next = 5000;
    assert_eq!(t.wake_at(), 5000);
    // 普通轮询：提前半个周期（最多 5 秒）唤醒，并受限流下限约束。
    t.start = 9_999_999;
    t.next = 100_000;
    assert_eq!(t.wake_at(), 95_000);
    t.limited_until = 97_000;
    assert_eq!(t.wake_at(), 97_000);
    t.rounds = 1;
    assert!(!t.immediate());
    assert_eq!(t.target(), 100_100);

    let mut done = store::create(sample(), at, "a", "guest")?;
    done.phase = Phase::Success;
    done.message = "预约成功".into();
    done.rounds = 3;
    done.room = "U8 (17)".into();
    done.owner = "***uest".into();
    done.form.topic = "周会".into();
    assert_eq!(
        done.summary(),
        "预约成功 · 已尝试 3 轮 · U8 (17) · 2030-01-02 14:30–16:00 · 周会 · ***uest"
    );
    for phase in [Phase::Review, Phase::Confirmed, Phase::Rejected] {
        done.phase = phase;
        assert!(done.summary().contains("U8 (17)"), "{phase:?}");
    }
    for phase in [
        Phase::Waiting,
        Phase::Running,
        Phase::Stopping,
        Phase::Stopped,
        Phase::Expired,
        Phase::Failed,
    ] {
        done.phase = phase;
        let s = done.summary();
        assert!(s.starts_with("预约成功 · 已尝试 3 轮"), "{phase:?}: {s}");
        assert!(!s.contains("U8 (17)"), "{phase:?}: {s}");
    }
    done.phase = Phase::Idle;
    assert_eq!(done.summary(), "尚未启动");
    Ok(())
}

#[test]
fn time_tomorrow_and_now() {
    set_clock(B);
    assert_eq!(crate::now(), B);
    assert_eq!(crate::time(B), "01/01 15:00:00");
    assert_eq!(crate::time(i64::MAX), "01/01 08:00:00");
    assert_eq!(crate::time(i64::MIN), "01/01 08:00:00");
    assert_eq!(crate::local(B).hour(), 15);
    assert_eq!(Some(crate::tomorrow()), NaiveDate::from_ymd_opt(2030, 1, 2));
    let mut t = Task::default();
    t.next = B - 100;
    assert_eq!(t.target_text(), "01/01 15:00:00.000");

    clear_clock();
}

#[test]
fn login_and_query_validation_without_network() -> Result<()> {
    fresh();
    let e = match crate::query("", 10, "epoch", &|| false) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(e.contains("请填写会议地点"), "{e}");
    let e = match crate::query("U8", 0, "epoch", &|| false) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(e.contains("最少人数须为正整数"), "{e}");
    let e = match crate::query("U8", 10, "missing-epoch", &|| false) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(e.contains("账号已变更"), "{e}");
    let e = match crate::test_login("", "pw", &|| false) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(e.contains("请输入 W3 账号"), "{e}");
    // 已保存其他账号时，空密码不回退到网络登录。
    let e = match crate::test_login("alice", "", &|| false) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(e.contains("请输入密码"), "{e}");
    Ok(())
}
