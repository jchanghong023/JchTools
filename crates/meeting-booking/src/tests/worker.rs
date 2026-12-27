use super::{
    empty_page, prepared, response, running_task, sample, session, session_with, set_clock,
    two_rooms, Calls, Mock, B, REQUEST_TIMES,
};
use crate::{
    api::{Error, Reply, Response, Transport},
    store, worker, Phase, Task,
};
use serde_json::{json, Value};

#[test]
fn prepare_window_and_consumed_boundary() -> crate::Result<()> {
    let mut t = store::create(sample(), B - 6000, "", "sample")?;
    assert_eq!(t.next, B);
    assert!(t.summary().contains("15:00:00.100"));
    assert!(!worker::begin(&mut t, B - 5001));
    assert!(worker::begin(&mut t, B - 5000));
    assert!(t.summary().contains("15:00:00.100"));
    assert_eq!(t.rounds, 1);
    t.schedule(B - 4000, 0);
    assert_eq!(t.next, B + 300_000);
    t.schedule(B, B + 299_500);
    assert_eq!(t.wake_at(), B + 299_500);
    assert!(!worker::begin(&mut t, B + 300_600));
    assert_eq!(t.next, B + 600_000);
    let mut short = sample();
    short.interval = 1;
    short.minutes = false;
    let mut t = store::create(short, B - 200, "", "sample")?;
    assert_eq!(t.wake_at(), B - 500);
    assert!(worker::begin(&mut t, B - 200));
    t.schedule(B - 600, 0);
    assert_eq!(t.next, B + 1000);
    t.start = t.target();
    assert_eq!(t.wake_at(), t.start);
    assert!(!worker::begin(&mut t, B + 1000));
    store::request_stop(&mut t);
    assert_eq!(t.next, 0);
    assert!(!t.summary().contains("计划提交"));
    Ok(())
}

#[test]
fn search_once_then_submit_at_first_allowed_millisecond() -> crate::Result<()> {
    for (immediate, offset, expected) in [
        (false, -5000, 100),
        (false, -1, 100),
        (false, 0, 100),
        (false, 99, 100),
        (false, 100, 100),
        (false, 725, 725),
        (true, -800, -800),
        (true, 0, 100),
        (true, 99, 100),
    ] {
        let t = prepared(immediate)?;
        set_clock(B + offset);
        let calls = Calls::default();
        let mut client = session(vec![two_rooms(), response(200, json!({"code":0}))], &calls);
        assert!(matches!(
            worker::round(&mut client, &t)?,
            worker::Outcome::Success
        ));
        let sent = calls.borrow();
        assert_eq!(sent.len(), 7);
        assert!(sent[5].0.ends_with("rooms:search"));
        assert_eq!(sent[6].2["roomBookings"][0]["roomId"], 17);
        drop(sent);
        REQUEST_TIMES.with_borrow(|times| assert_eq!(times[5..], [B + offset, B + expected]));
        assert_eq!(store::read(&store::connect()?)?.rounds, 1);
    }
    Ok(())
}

#[test]
fn incomplete_empty_and_stale_candidates_never_submit() -> crate::Result<()> {
    let room = json!({"id":17,"displayName":"U8-A","capacity":10});
    for (responses, offset, pages) in [
        (vec![response(200, json!({"rooms":[]}))], -5000, 1),
        (
            vec![
                response(200, json!({"rooms":vec![room.clone();30],"totalSize":31})),
                response(503, Value::Null),
            ],
            -5000,
            2,
        ),
        (vec![two_rooms()], 300_000, 1),
    ] {
        let mut t = prepared(false)?;
        set_clock(B + offset);
        let calls = Calls::default();
        let mut client = session(responses, &calls);
        let _ = worker::round(&mut client, &t)?;
        assert_eq!(calls.borrow().len(), 5 + pages);
        assert!(calls
            .borrow()
            .iter()
            .all(|(_, _, body)| body.get("roomBookings").is_none()));
        t.schedule(crate::now(), 0);
        assert!(t.next > B);
    }
    Ok(())
}

#[test]
fn registration_failure_and_cancel_prevent_submission() -> crate::Result<()> {
    for action in ["stop", "deadline", "account", "storage"] {
        let t = prepared(false)?;
        match action {
            "stop" => store::stop(&t.id)?,
            "deadline" => set_clock(t.start),
            "account" => store::configure(None)?,
            _ => store::connect()?
                .execute_batch(
                    "CREATE TRIGGER reject_pending BEFORE UPDATE ON meeting_state
                 WHEN json_extract(NEW.task,'$.pending') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT,'write failed'); END;",
                )
                .map_err(|e| e.to_string())?,
        }
        let calls = Calls::default();
        let mut client = session(vec![two_rooms()], &calls);
        let result = worker::round(&mut client, &t);
        if action == "storage" {
            assert_eq!(result.err().as_deref(), Some(store::DB));
            assert_eq!(calls.borrow().len(), 6);
        } else {
            assert!(matches!(result?, worker::Outcome::Stop));
            assert!(calls.borrow().is_empty());
        }
        assert!(store::read(&store::connect()?)?.pending.is_none());
    }
    Ok(())
}

#[test]
fn refresh_and_rate_limit_keep_original_budgets() -> crate::Result<()> {
    let t = prepared(false)?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(429, Value::Null),
            response(429, Value::Null),
        ],
        &calls,
    );
    assert!(
        matches!(worker::round(&mut client,&t)?, worker::Outcome::Later(until) if until == B + 3100)
    );
    REQUEST_TIMES
        .with_borrow(|times| assert_eq!(times[6..], [B + 100, B + 100, B + 100, B + 1600]));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(_, _, body)| body.get("roomBookings").is_some())
            .count(),
        3
    );
    Ok(())
}

#[test]
fn verification_retries_do_not_start_new_rounds() -> crate::Result<()> {
    let mut t = prepared(false)?;
    t.pending = Some("original-submit".into());
    t.room_id = "17".into();
    t.next = 0;

    for (status, until) in [(503, 0), (429, B + 1500)] {
        set_clock(B);
        store::modify(|_, current| {
            *current = t.clone();
            Ok(())
        })?;
        let calls = Calls::default();
        let mut client = session(vec![response(status, serde_json::Value::Null)], &calls);
        assert!(matches!(
            worker::round(&mut client, &t)?,
            worker::Outcome::Later(retry) if retry == until
        ));
        assert!(calls
            .borrow()
            .last()
            .is_some_and(|c| c.0.ends_with("spans:search")));

        t.schedule(B, until);
        let wake = t.wake_at();
        assert!(worker::begin(&mut t, wake));
        assert_eq!(t.rounds, 1, "核实重试不应计作新一轮");
        assert_eq!(t.pending.as_deref(), Some("original-submit"));
        assert!(t.summary().starts_with("正在查询预约结果"));
    }

    t.pending = None;
    t.schedule(t.last, 0);
    let wake = t.wake_at();
    assert!(worker::begin(&mut t, wake));
    assert_eq!(t.rounds, 2, "下一轮实际预约应正常计数");
    Ok(())
}

#[test]
fn two_empty_queries_then_next_room() -> crate::Result<()> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(200, json!({"code":9876})),
            empty_page(),
            empty_page(),
            response(200, json!({"code":0})),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Success
    ));
    // 核实等待在固定时钟上推进 5 秒，不进行真实睡眠。
    assert!(crate::now() >= B + 5000);
    let sent = calls.borrow();
    assert_eq!(sent.len(), 10);
    assert_eq!(sent[6].2["roomBookings"][0]["roomId"], 17);
    for (path, headers, body) in &sent[7..9] {
        assert_eq!(
            path,
            "/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search"
        );
        assert!(headers.contains("Authorization: first"));
        assert_eq!(
            *body,
            json!({"bookerId":"","bookerOrConvenerId":"sample","completeRoomBooking":true,
            "queryAll":false,"searchKey":"","state":"to_attend","timeOrder":"asc","startTimeFrom":t.start/1000,"startTimeTo":t.start/1000+90*60-1})
        );
    }
    assert_eq!(sent[9].2["roomBookings"][0]["roomId"], 18);
    drop(sent);
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.phase, Phase::Success);
    assert_eq!(saved.rounds, 1);
    assert!(saved.pending.is_none());
    assert!(saved.logs.iter().any(|line| line.contains("业务码 9876")));
    Ok(())
}

#[test]
fn delay_then_hit_never_resubmits() -> crate::Result<()> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(500, Value::Null),
            empty_page(),
            response(
                200,
                json!({"spans":[{"roomId":"17","startTime":t.start/1000,
                    "endTime":t.start/1000+90*60,"length":90}],"totalSize":1}),
            ),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Success
    ));
    assert_eq!(calls.borrow().len(), 9);
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.room_id, "17");
    assert_eq!(saved.phase, Phase::Success);
    Ok(())
}

#[test]
fn malformed_span_keeps_pending_for_recheck() -> crate::Result<()> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(500, Value::Null),
            response(200, json!({"totalSize":1,"spans":[{}]})),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Failed(Error::Protocol)
    ));
    let saved = store::read(&store::connect()?)?;
    assert!(saved.pending.is_some());
    assert_eq!(saved.phase, Phase::Running);
    assert!(!saved.logs.iter().any(|line| line.contains("查询确认预约成功")));
    Ok(())
}


#[test]
fn incomplete_page_keeps_pending_and_recovers_before_search() -> crate::Result<()> {
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(202, json!({})),
            response(200, json!({"totalSize":1,"spans":[]})),
            response(429, Value::Null),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(
                200,
                json!({"totalSize":16,"spans":vec![json!({"roomId":18});15]}),
            ),
            response(
                200,
                json!({"totalSize":16,"spans":[{"roomId":"17","startTime":t.start/1000,
                    "endTime":t.start/1000+90*60,"length":90}]}),
            ),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Failed(Error::Protocol)
    ));
    let pending = store::read(&store::connect()?)?;
    assert!(pending.pending.is_some());
    assert!(
        matches!(worker::round(&mut client,&pending)?,worker::Outcome::Later(until) if until>crate::now())
    );
    assert_eq!(store::read(&store::connect()?)?.pending, pending.pending);
    set_clock(B + 1500);
    assert!(matches!(
        worker::round(&mut client, &pending)?,
        worker::Outcome::Failed(Error::VerificationRestart)
    ));
    assert_eq!(store::read(&store::connect()?)?.pending, pending.pending);
    assert!(matches!(
        worker::round(&mut client, &pending)?,
        worker::Outcome::Success
    ));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/bookings"))
            .count(),
        1
    );
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("rooms:search"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn legacy_and_cancelled_tasks() -> crate::Result<()> {
    let mut t = running_task()?;
    t.phase = Phase::Review;
    t.room = "U8 (17)".into();
    t.pending = Some("previous".into());
    store::interrupted(&mut t);
    assert_eq!(t.phase, Phase::Waiting);
    assert_eq!(t.room_id, "17");
    assert_eq!(t.pending.as_deref(), Some("previous"));
    let mut expired = t.clone();
    expired.start = crate::now();
    store::interrupted(&mut expired);
    assert_eq!(expired.phase, Phase::Expired);
    store::request_stop(&mut t);
    store::interrupted(&mut t);
    assert_eq!(t.phase, Phase::Stopped);
    assert!(t.pending.is_none());
    Ok(())
}

#[test]
fn stop_deadline_and_account_change_prevent_lookup() -> crate::Result<()> {
    for action in ["stop", "deadline", "credentials"] {
        let mut t = running_task()?;
        t.pending = Some("previous".into());
        store::modify(|_, current| {
            *current = t.clone();
            Ok(())
        })?;
        match action {
            "stop" => store::stop(&t.id)?,
            "deadline" => store::modify(|_, current| {
                current.start = crate::now();
                Ok(())
            })?,
            _ => store::configure(None)?,
        }
        let calls = Calls::default();
        let mut client = session(vec![], &calls);
        assert!(matches!(
            worker::round(&mut client, &t)?,
            worker::Outcome::Stop
        ));
        assert!(calls.borrow().is_empty());
        let saved = store::read(&store::connect()?)?;
        assert_eq!(saved.pending, t.pending);
        if action == "credentials" {
            assert_eq!(saved.phase, Phase::Running);
            assert_eq!(saved.account, "sample");
        }
    }
    Ok(())
}

#[test]
fn stop_during_submission_settles_only_the_inflight_booking() -> crate::Result<()> {
    struct StopBeforeReply {
        transport: Mock,
        task_id: String,
    }

    impl Transport for StopBeforeReply {
        fn request(
            &mut self,
            url: &url::Url,
            headers: &str,
            body: Option<&[u8]>,
            cancel: &dyn Fn() -> bool,
        ) -> Reply<Response> {
            let reply = self.transport.request(url, headers, body, cancel);
            if url.path().ends_with("/bookings") && !matches!(reply, Err(Error::Cancelled)) {
                let db = store::connect().map_err(|_| Error::Protocol)?;
                let sent = store::read(&db).map_err(|_| Error::Protocol)?;
                assert_eq!(sent.phase, Phase::Running);
                assert_eq!(sent.room_id, "17");
                assert!(sent.pending.is_some(), "发送前必须持久保存提交");
                assert_eq!(crate::stop(&self.task_id), Ok(()));
                let stopping = store::read(&db).map_err(|_| Error::Protocol)?;
                assert_eq!(stopping.phase, Phase::Stopping);
                assert_eq!(stopping.next, 0);
                assert_eq!(stopping.pending, sent.pending);
            }
            reply
        }
    }

    for (reply, expected) in [
        (response(200, json!({"code":0})), Phase::Success),
        (response(503, Value::Null), Phase::Stopped),
    ] {
        let task = running_task()?;
        let calls = Calls::default();
        let mut client = session_with(vec![two_rooms(), reply], &calls, |transport| {
            Box::new(StopBeforeReply {
                transport,
                task_id: task.id.clone(),
            })
        });
        let outcome = worker::round(&mut client, &task)?;
        assert!(matches!(
            (expected, outcome),
            (Phase::Success, worker::Outcome::Success) | (Phase::Stopped, worker::Outcome::Stop)
        ));
        let saved = store::read(&store::connect()?)?;
        assert_eq!(saved.phase, expected);
        assert_eq!(saved.room_id, "17");
        assert_eq!(saved.rounds, 1);
        assert_eq!(saved.next, 0);
        assert!(saved.pending.is_none());
        if expected == Phase::Stopped {
            assert!(saved.summary().contains("预约结果未确认"));
            assert!(saved.summary().contains("U8-A"));
        }
        let calls = calls.borrow();
        assert_eq!(
            calls
                .iter()
                .filter(|(path, _, _)| path.ends_with("/bookings"))
                .count(),
            1
        );
        assert!(!calls
            .iter()
            .any(|(path, _, _)| path.ends_with("spans:search")));
    }
    Ok(())
}

#[test]
fn pending_approval_rechecks_without_resubmitting() -> crate::Result<()> {
    let t = running_task()?;
    let calls = Calls::default();
    let pending = json!({"approveState":"pending","roomId":"17","startTime":t.start/1000,
        "endTime":t.start/1000+90*60,"length":90});
    let mut client = session(
        vec![
            two_rooms(),
            response(500, Value::Null),
            response(200, json!({"spans":[pending.clone()],"totalSize":1})),
            response(
                200,
                json!({"spans":[pending,{"approveState":"approved","roomId":"17",
                    "startTime":t.start/1000,"endTime":t.start/1000+90*60,"length":90}],"totalSize":2}),
            ),
        ],
        &calls,
    );
    worker::round(&mut client, &t)?;
    let saved = store::read(&store::connect()?)?;
    assert!(saved.pending.is_some());
    assert_eq!(saved.phase, Phase::Running);
    assert!(matches!(
        worker::round(&mut client, &saved)?,
        worker::Outcome::Success
    ));
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/bookings"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn selection_and_limit_filtering() -> crate::Result<()> {
    // 仅提交用户选择的会议室。
    let mut t = prepared(false)?;
    t.form.selection = Some(["18".to_string()].into_iter().collect());
    store::modify(|_, current| {
        current.form.selection = t.form.selection.clone();
        Ok(())
    })?;
    let calls = Calls::default();
    let mut client = session(vec![two_rooms(), response(200, json!({"code":0}))], &calls);
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Success
    ));
    assert_eq!(calls.borrow()[6].2["roomBookings"][0]["roomId"], 18);
    drop(calls);

    // 超过会议室最长时长的候选被跳过，选择下一间。
    let mut t = prepared(false)?;
    t.form.selection = None;
    store::modify(|_, current| {
        current.form.selection = None;
        Ok(())
    })?;
    let limited = response(
        200,
        json!({"rooms":[
            {"id":17,"displayName":"U8-A","capacity":10,"maxBookingTime":30},
            {"id":18,"displayName":"U8-B","capacity":11}
        ]}),
    );
    let calls = Calls::default();
    let mut client = session(vec![limited, response(200, json!({"code":0}))], &calls);
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Success
    ));
    assert_eq!(calls.borrow()[6].2["roomBookings"][0]["roomId"], 18);
    assert!(store::read(&store::connect()?)?
        .logs
        .iter()
        .any(|line| line.contains("超过最长预约时长")));
    Ok(())
}

#[test]
fn final_send_gate_honors_stop_or_deadline_after_transport_preparation() -> crate::Result<()> {
    struct PreparedTransport {
        inner: Mock,
        task: Task,
        deadline: bool,
    }

    impl Transport for PreparedTransport {
        fn request(
            &mut self,
            url: &url::Url,
            headers: &str,
            body: Option<&[u8]>,
            cancel: &dyn Fn() -> bool,
        ) -> Reply<Response> {
            if url.path().ends_with("/bookings") {
                if self.deadline {
                    set_clock(self.task.start);
                } else {
                    store::stop(&self.task.id).map_err(|_| Error::Protocol)?;
                }
                let snapshot = store::snapshot().map_err(|_| Error::Protocol)?;
                assert_eq!(snapshot.phase, Phase::Stopping);
                assert_eq!(snapshot.next, 0);
                assert!(!snapshot.summary().contains("计划提交"));
            }
            self.inner.request(url, headers, body, cancel)
        }
    }

    for deadline in [false, true] {
        let task = prepared(false)?;
        let calls = Calls::default();
        let mut client = session_with(vec![two_rooms()], &calls, |inner| {
            Box::new(PreparedTransport {
                inner,
                task: task.clone(),
                deadline,
            })
        });
        assert!(matches!(
            worker::round(&mut client, &task)?,
            worker::Outcome::Stop
        ));
        assert!(calls
            .borrow()
            .iter()
            .all(|(path, _, _)| !path.ends_with("/bookings")));
        let saved = store::read(&store::connect()?)?;
        assert!(saved.pending.is_none());
        assert!(saved.unconfirmed.is_none());
    }
    Ok(())
}

#[test]
fn same_account_rotation_cannot_bypass_a_submission_rate_limit() -> crate::Result<()> {
    let task = prepared(false)?;
    let db = store::connect()?;
    db.execute_batch(
        "CREATE TRIGGER rotate_credentials AFTER UPDATE OF task ON meeting_state
         WHEN json_extract(OLD.task,'$.pending') IS NOT NULL
           AND json_extract(NEW.task,'$.pending') IS NULL
           AND json_extract(NEW.task,'$.logs[0]') LIKE '%预约请求被限流'
         BEGIN
            UPDATE meeting_state
            SET task=json_set(NEW.task,'$.epoch','replacement'),epoch='replacement'
            WHERE id=1;
         END;",
    )
    .map_err(|e| e.to_string())?;
    let calls = Calls::default();
    let mut rate = response(429, Value::Null);
    rate.headers = "Retry-After: 360".into();
    let mut client = session(vec![two_rooms(), rate], &calls);
    assert!(matches!(
        worker::round(&mut client, &task)?,
        worker::Outcome::Stop
    ));
    assert_eq!(calls.borrow().len(), 7);
    let mut resumed = store::read(&db)?;
    assert_eq!(resumed.epoch, "replacement");
    assert_eq!(resumed.limited_until, B + 360_100);
    store::interrupted(&mut resumed);
    assert_eq!(resumed.next, B + 600_000);
    assert!(resumed.wake_at() >= B + 360_100);
    Ok(())
}

#[test]
fn verification_hit_from_inflight_query_survives_stop_or_deadline() -> crate::Result<()> {
    struct PendingLookup {
        inner: Mock,
        task: Task,
        deadline: bool,
    }

    impl Transport for PendingLookup {
        fn request(
            &mut self,
            url: &url::Url,
            headers: &str,
            body: Option<&[u8]>,
            cancel: &dyn Fn() -> bool,
        ) -> Reply<Response> {
            let reply = self.inner.request(url, headers, body, cancel);
            if url.path().ends_with("spans:search") {
                if self.deadline {
                    set_clock(self.task.start);
                } else {
                    store::stop(&self.task.id).map_err(|_| Error::Protocol)?;
                }
            }
            reply
        }
    }

    for deadline in [true, false] {
        let task = running_task()?;
        let calls = Calls::default();
        let hit = response(
            200,
            json!({"spans":[{"roomId":"17","startTime":task.start/1000,
                "endTime":task.start/1000+90*60,"length":90}],"totalSize":1}),
        );
        let mut client = session_with(
            vec![two_rooms(), response(202, json!({})), hit],
            &calls,
            |inner| {
                Box::new(PendingLookup {
                    inner,
                    task: task.clone(),
                    deadline,
                })
            },
        );
        assert!(matches!(
            worker::round(&mut client, &task)?,
            worker::Outcome::Success
        ));
        let saved = store::snapshot()?;
        assert_eq!(saved.phase, Phase::Success);
        assert_eq!(saved.room_id, "17");
        assert!(saved.pending.is_none());
        assert_eq!(calls.borrow().len(), 8);
    }
    Ok(())
}

#[test]
fn immediate_window_survives_clock_rollback_and_consumes_the_sent_boundary() -> crate::Result<()> {
    let mut task = prepared(true)?;
    task.last = B + 50;
    set_clock(B - 1000);
    let calls = Calls::default();
    let mut client = session(vec![two_rooms(), response(200, json!({"code":0}))], &calls);
    assert!(matches!(
        worker::round(&mut client, &task)?,
        worker::Outcome::Success
    ));
    REQUEST_TIMES.with_borrow(|times| assert_eq!(times.last(), Some(&(B + 100))));

    let task = prepared(true)?;
    set_clock(B + 150);
    let calls = Calls::default();
    let mut client = session(vec![two_rooms()], &calls);
    let _ = worker::round(&mut client, &task)?;
    let mut saved = store::read(&store::connect()?)?;
    set_clock(B - 500);
    saved.schedule(crate::now(), 0);
    assert_eq!(saved.next, B + 300_000);
    assert!(calls.borrow()[6].0.ends_with("/bookings"));
    Ok(())
}

#[test]
fn resumed_verification_ends_old_round_without_searching_or_resubmitting() -> crate::Result<()> {
    let mut task = running_task()?;
    task.pending = Some("old-B".into());
    task.room_id = "18".into();
    task.anchor = B;
    store::interrupted(&mut task);
    set_clock(B + 120_000);
    assert!(worker::begin(&mut task, crate::now()));
    store::modify(|_, t| {
        *t = task.clone();
        Ok(())
    })?;
    let calls = Calls::default();
    let mut client = session(vec![empty_page(), empty_page(), two_rooms()], &calls);
    assert!(matches!(
        worker::round(&mut client, &task)?,
        worker::Outcome::Later(0)
    ));
    let mut saved = store::read(&store::connect()?)?;
    assert_eq!(saved.rounds, 1);
    assert!(saved.pending.is_none());
    assert!(calls
        .borrow()
        .iter()
        .skip(5)
        .all(|(path, _, _)| path.ends_with("spans:search")));
    saved.schedule(crate::now(), 0);
    assert_eq!(saved.next, B + 300_000);
    Ok(())
}

#[test]
fn service_entry_validation_and_maintenance_idle() {
    super::fresh();
    set_clock(B);
    let errors = [
        worker::service(None),
        worker::service(Some("not-a-uuid")),
        worker::service(Some("")),
    ];
    for result in errors {
        assert!(
            matches!(&result, Err(e) if e.contains("无效预约任务")),
            "{result:?}"
        );
    }
    assert_eq!(worker::service(Some("--stop")), Ok(()));
}

#[test]
fn history_and_crash_recovery() -> crate::Result<()> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join("state.sqlite3");
    let mut db = rusqlite::Connection::open(&path).map_err(|e| e.to_string())?;
    db.execute_batch(include_str!("../schema.sql"))
        .map_err(|e| e.to_string())?;
    store::transaction(&mut db, |_, t| {
        *t = Task {
            phase: Phase::Running,
            pending: Some("first".into()),
            room: "A".into(),
            ..Task::default()
        };
        for i in 0..301 {
            t.log(&format!("第{i}条"));
        }
        store::request_stop(t);
        assert_eq!(t.phase, Phase::Stopping);
        Ok(())
    })?;
    drop(db);
    let mut db = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    store::transaction(&mut db, |_, t| {
        assert_eq!(t.logs.len(), 300);
        assert!(t.logs[0].ends_with("第300条"));
        store::interrupted(t);
        assert_eq!(t.phase, Phase::Stopped);
        assert!(t.pending.is_none());
        assert_eq!(t.room, "A");
        Ok(())
    })
}

#[test]
fn rejected_room_moves_to_next_and_refresh_exhaustion_fails() -> crate::Result<()> {
    // 第一间被拒后尝试下一间。
    let t = running_task()?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(400, json!({"code":11007})),
            response(200, json!({"code":0})),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Success
    ));
    assert_eq!(calls.borrow()[7].2["roomBookings"][0]["roomId"], 18);
    drop(calls);

    // 会话刷新后再次失效时，本轮以认证失败收敛。
    let t = prepared(false)?;
    let calls = Calls::default();
    let mut client = session(
        vec![
            two_rooms(),
            response(401, Value::Null),
            response(200, json!({"token":"second"})),
            response(401, Value::Null),
        ],
        &calls,
    );
    assert!(matches!(
        worker::round(&mut client, &t)?,
        worker::Outcome::Failed(Error::Auth)
    ));
    Ok(())
}
