use super::*;
use crate::tests::{fresh, B};
#[cfg(windows)]
use {
    crate::tests::{response, sample, session, two_rooms, Calls},
    serde_json::{json, Value},
};

fn save(task: &Task) -> Result<()> {
    store::modify(|_, current| {
        *current = task.clone();
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn cancelling_tray_exit_keeps_the_scheduled_round_in_its_period() -> Result<()> {
    fresh();
    crate::tests::set_clock(B - 6000);
    let task = store::create(sample(), B - 6000, "", "sample")?;
    save(&task)?;
    exit_request(ExitPhase::Prepare, &task.id, store::connect)?;
    let mut paused = PausedRound::default();
    paused.observe(&task, B - 5000);
    crate::tests::set_clock(B + 1000);
    exit_request(ExitPhase::Cancel, &task.id, store::connect)?;
    let mut waiting = store::read(&store::connect()?)?;
    let cancelled = Some((B - 6000, B + 1000));
    assert!(paused.begin(&mut waiting, now(), cancelled));
    assert_eq!(waiting.next, B);
    assert_eq!(waiting.rounds, 1);
    assert_eq!(waiting.phase, Phase::Running);
    paused.observe(&task, B - 5000);
    let mut late = task.clone();
    assert!(!paused.begin(&mut late, B + 300_000, cancelled));
    assert_eq!(late.rounds, 0);
    paused.observe(&task, B - 5000);
    let mut replaced = task;
    replaced.epoch = "replacement".into();
    assert!(!paused.begin(&mut replaced, now(), cancelled));
    assert_eq!(replaced.rounds, 0);
    Ok(())
}

#[test]
fn cancelled_pause_must_span_target_even_when_no_poll_fits_the_preparation_window() -> Result<()> {
    fresh();
    for (window, expected) in [
        (Some((B - 6000, B + 99)), false),
        (Some((B + 101, B + 200)), false),
        (None, false),
        (Some((B - 6000, B + 200)), true),
        (Some((B + 10, B + 150)), true),
    ] {
        let mut task = store::create(crate::tests::sample(), B - 6000, "", "sample")?;
        task.limited_until = B;
        assert_eq!(task.wake_at(), B);
        let mut paused = PausedRound::default();
        paused.observe(&task, B - 50);
        assert_eq!(paused.begin(&mut task, B + 200, window), expected);
        assert_eq!(task.next, if expected { B } else { B + 300_000 });
    }
    Ok(())
}

#[test]
fn recovery_rolls_back_a_hot_journal_before_deciding_if_work_remains() -> Result<()> {
    fresh();
    let task = Task {
        id: "committed".into(),
        phase: Phase::Stopped,
        ..Task::default()
    };
    save(&task)?;
    let db = store::connect()?;
    let path = std::path::PathBuf::from(db.path().ok_or("缺少测试数据库路径")?);
    let journal = path.with_file_name("meeting.sqlite3-journal");
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; BEGIN IMMEDIATE;
         UPDATE meeting_state SET task='未提交';
         CREATE TABLE spill AS SELECT zeroblob(262144) AS payload;",
    )
    .map_err(|e| e.to_string())?;
    let image = std::fs::read(&path).map_err(|e| e.to_string())?;
    let rollback = std::fs::read(&journal).map_err(|e| e.to_string())?;
    assert_eq!(&rollback[..8], &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    drop(db);
    std::fs::write(&path, image).map_err(|e| e.to_string())?;
    std::fs::write(&journal, rollback).map_err(|e| e.to_string())?;
    recover_once()?;
    let saved = store::snapshot()?;
    assert_eq!(saved.id, task.id);
    assert_eq!(saved.phase, Phase::Stopped);
    Ok(())
}

#[cfg(windows)]
#[test]
fn recovered_booking_moves_to_the_successor_without_losing_the_submission() -> Result<()> {
    fresh();
    let root = store::root()?;
    let old = root.join("旧版");
    let new = root.join("新版");
    std::fs::create_dir(&old).map_err(|e| e.to_string())?;
    std::fs::create_dir(&new).map_err(|e| e.to_string())?;
    std::fs::write(
        new.join(".jchtools-entry-source"),
        format!("{}|{}|", old.display(), old.display()),
    )
    .map_err(|e| e.to_string())?;
    let mut task = store::create(sample(), B, "original-version", "sample")?;
    task.exe = old.join("JchTools.exe");
    task.phase = Phase::Running;
    task.pending = Some("original-submission".into());
    save(&task)?;
    let running = new.canonicalize().map_err(|e| e.to_string())?;
    let listen = |_: &str| Ok(());
    assert!(recover_at(&task, &running, || Ok(Some(old.clone())), listen).is_err());
    let mut unrelated = task.clone();
    unrelated.exe = root.join("其他安装").join("JchTools.exe");
    save(&unrelated)?;
    assert!(recover_at(&unrelated, &running, || Ok(Some(new.clone())), listen).is_err());
    let retained = store::read(&store::connect()?)?;
    assert_eq!(retained.exe, unrelated.exe);
    assert_eq!(retained.pending, task.pending);
    save(&task)?;
    std::fs::remove_dir(&old).map_err(|e| e.to_string())?;
    recover_at(&task, &running, || Ok(Some(new)), listen)?;
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.exe, running.join("JchTools.exe"));
    assert_eq!(saved.id, task.id);
    assert_eq!(saved.pending, task.pending);
    assert_eq!(saved.phase, Phase::Waiting);
    Ok(())
}

#[test]
fn startup_retries_the_transaction_under_lease_and_checks_identity_again() -> Result<()> {
    for replace in [false, true] {
        fresh();
        let task = Task {
            id: Uuid::new_v4().to_string(),
            phase: Phase::Stopping,
            launched: B,
            pending: Some("original".into()),
            rounds: 2,
            ..Task::default()
        };
        save(&task)?;
        let db = store::connect()?;
        db.execute_batch(
            "CREATE TRIGGER fail_start BEFORE UPDATE OF task ON meeting_state
             BEGIN SELECT RAISE(ABORT, '临时写入失败'); END;",
        )
        .map_err(|e| e.to_string())?;
        let mut retried = false;
        let result = start_registered_with(&task.id, || {
            assert!(!retried);
            retried = true;
            assert!(store::lease().unwrap().is_none());
            let mut current = store::read(&db).unwrap();
            assert_eq!(current.launched, B);
            assert_eq!(current.pending.as_deref(), Some("original"));
            db.execute_batch("DROP TRIGGER fail_start").unwrap();
            if replace {
                current.id = "replacement".into();
                save(&current).unwrap();
            }
        });
        assert!(retried);
        let saved = store::read(&db)?;
        assert_eq!(saved.rounds, 2);
        if replace {
            assert_eq!(result, Err("任务已更换".into()));
            assert_eq!(saved.id, "replacement");
            assert_eq!(saved.launched, B);
            assert_eq!(saved.pending.as_deref(), Some("original"));
        } else {
            result?;
            assert_eq!(saved.id, task.id);
            assert_eq!(saved.launched, 0);
            assert_eq!(saved.phase, Phase::Stopped);
        }
        assert!(store::lease()?.is_some());
    }
    Ok(())
}

#[test]
fn worker_rejects_expired_launch_and_releases_lease_after_stop() -> Result<()> {
    fresh();
    let id = Uuid::new_v4().to_string();
    let mut task = Task {
        id,
        ..Task::default()
    };
    save(&task)?;
    let result = serve(Some(&task.id), |_| Ok(()));
    assert_eq!(result, Err("任务已结束".into()));
    task.phase = Phase::Stopping;
    task.launched = B;
    task.pending = Some("previous-submission".into());
    save(&task)?;
    serve(Some(&task.id), |_| Ok(()))?;
    let ended = store::read(&store::connect()?)?;
    assert_eq!(ended.phase, Phase::Stopped);
    assert_eq!(ended.launched, 0);
    assert_eq!(ended.pending, None);
    assert!(store::lease()?.is_some());
    Ok(())
}

#[test]
fn maintenance_only_stops_booking_for_matching_installation() -> Result<()> {
    fresh();
    let folder = tempfile::tempdir().map_err(|e| e.to_string())?;
    let installed = folder.path().join("JchTools.exe");
    let other = folder.path().join("other.exe");
    let mut task = Task {
        id: "booking".into(),
        phase: Phase::Waiting,
        exe: other.clone(),
        start: B + 60_000,
        ..Task::default()
    };
    save(&task)?;
    assert_eq!(
        maintenance_at(&task, folder.path()),
        Err("无法确认目标安装目录".into())
    );
    std::fs::File::create(&installed).map_err(|e| e.to_string())?;
    assert_eq!(
        maintenance_at(&task, folder.path()),
        Err("无法核对预约后台路径".into())
    );
    std::fs::File::create(other).map_err(|e| e.to_string())?;
    assert_eq!(
        maintenance_at(&task, folder.path()),
        Err("目标目录与预约后台不符".into())
    );
    assert_eq!(store::read(&store::connect()?)?.phase, Phase::Waiting);

    task.exe = installed;
    save(&task)?;
    maintenance_at(&task, folder.path())?;
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.phase, Phase::Stopped);
    assert_eq!(saved.message, "已停止");
    Ok(())
}

#[cfg(windows)]
fn next_task() -> Result<Task> {
    fresh();
    store::configure(Some(("sample", "fixture-password")))?;
    let (_, epoch) = store::account()?;
    let mut form = sample();
    form.immediate = true;
    Ok(store::create(form, B, &epoch, "sample")?)
}

#[cfg(windows)]
#[test]
fn worker_persists_completed_round() -> Result<()> {
    let t = next_task()?;
    save(&t)?;
    let calls = Calls::default();
    assert!(run(&t.id, |_, _| Ok(session(
        vec![two_rooms(), response(200, json!({"code":0}))],
        &calls,
    )))?);
    let saved = store::read(&store::connect()?)?;
    assert_eq!(saved.phase, Phase::Success);
    assert_eq!(saved.room, "U8-A (17)");
    assert_eq!(saved.rounds, 1);
    Ok(())
}

#[cfg(windows)]
#[test]
fn worker_reschedules_failures_and_retains_unconfirmed_submission_until_stopped() -> Result<()> {
    for (pending, open_failed, reason) in [
        (false, true, "会话创建失败 · 计划提交"),
        (false, false, "会议服务响应格式异常 · 计划提交"),
        (true, false, "等待重新查询预约结果 · 下次核实"),
    ] {
        let mut t = next_task()?;
        if pending {
            t.form.immediate = false;
            t.pending = Some("original-submission".into());
            t.rounds = 3;
        }
        save(&t)?;
        let db = store::connect()?;
        // 用例在已检查的本地调度状态落盘后停止。不等待下一轮真实计时。
        db.execute_batch(
            "CREATE TRIGGER stop_after_schedule AFTER UPDATE OF task ON meeting_state
             WHEN json_extract(OLD.task,'$.phase') = 'Running'
                AND json_extract(NEW.task,'$.phase') = 'Waiting'
             BEGIN
                 UPDATE meeting_state SET task=json_set(NEW.task,'$.phase','Stopping') WHERE id=1;
             END;",
        )
        .map_err(|e| e.to_string())?;
        let calls = Calls::default();
        assert!(!run(&t.id, |_, _| {
            if open_failed {
                return Err("会话创建失败".into());
            }
            let reply = if pending {
                response(429, Value::Null)
            } else {
                response(200, json!({}))
            };
            Ok(session(vec![reply], &calls))
        })?);
        let stopped = store::read(&db)?;
        assert_eq!(stopped.phase, Phase::Stopped);
        assert_eq!(stopped.rounds, if pending { 3 } else { 1 });
        assert!(
            stopped.logs.iter().any(|line| line.contains(reason)),
            "{:?}",
            stopped.logs
        );
        assert!(!calls
            .borrow()
            .iter()
            .any(|(path, _, _)| path.ends_with("/bookings")));
    }
    Ok(())
}
