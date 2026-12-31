#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::IntervalUnit;
use rusqlite::OptionalExtension;
use std::collections::BTreeMap;
use std::path::Path;

fn task_at(dir: &Path, name: &str) -> Task {
    Task {
        id: 0,
        name: name.into(),
        command: "echo ok".into(),
        working_directory: dir.to_string_lossy().into_owned(),
        interval: 5,
        unit: IntervalUnit::Minutes,
        enabled: true,
        shell: "cmd.exe".into(),
        environment: BTreeMap::new(),
        timeout_seconds: None,
    }
}

fn raw_one(db: &Connection, sql: &str, id: i64) -> Option<i64> {
    db.query_row(sql, [id], |r| r.get::<_, Option<i64>>(0))
        .optional()
        .expect("查询")
        .flatten()
}

#[test]
fn validate_and_period_edges() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "任务");
    assert!(validate(&task).is_ok());
    task.shell = "POWERSHELL.EXE".into();
    assert!(validate(&task).is_ok(), "shell 大小写不敏感");
    task.name = "  ".into();
    assert!(validate(&task).is_err());
    task.name = "任务".into();
    task.command = "".into();
    assert!(validate(&task).is_err());
    task.command = "echo ok".into();
    task.interval = 0;
    assert!(validate(&task).is_err());
    assert!(period(&task).is_err());
    task.interval = u64::MAX;
    assert!(period(&task).is_err(), "周期溢出必须拒绝");
    task.interval = 2;
    task.unit = IntervalUnit::Hours;
    assert_eq!(period(&task).unwrap(), 7_200_000);
    task.unit = IntervalUnit::Minutes;
    assert_eq!(period(&task).unwrap(), 120_000);
    task.shell = "sh".into();
    assert!(validate(&task).is_err());
    task.shell = "cmd.exe".into();
    task.timeout_seconds = Some(0);
    assert!(validate(&task).is_err());
    task.timeout_seconds = Some(u64::try_from(i64::MAX).unwrap() + 1);
    assert!(validate(&task).is_err());
    task.timeout_seconds = Some(30);
    task.environment.insert("A=B".into(), "x".into());
    assert!(validate(&task).is_err());
    task.environment.clear();
    task.environment.insert("".into(), "x".into());
    assert!(validate(&task).is_err());
    task.environment.clear();
    task.environment.insert("A\0B".into(), "x".into());
    assert!(validate(&task).is_err());
    task.environment.clear();
    task.environment.insert("A".into(), "x\0y".into());
    assert!(validate(&task).is_err());
    task.environment.clear();
    assert!(validate(&task).is_ok());
}

#[test]
fn now_and_advance_pure_helpers() {
    assert_eq!(advance(0, 100, 0), 100);
    assert_eq!(advance(0, 100, 250), 300);
    assert_eq!(advance(100, 100, 99), 200);
}

#[test]
fn save_update_enable_delete_lifecycle() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "生命周期");
    task.enabled = false;
    let id = crate::save(&task).unwrap();
    assert!(id > 0);
    let snapshot = crate::list().unwrap();
    assert_eq!(snapshot.tasks.len(), 1);
    assert_eq!(snapshot.tasks[0].task.id, id);
    assert!(!snapshot.tasks[0].task.enabled);
    assert_eq!(snapshot.tasks[0].next_run, None);
    assert_eq!(snapshot.tasks[0].current_status, "空闲");
    assert_eq!(snapshot.tasks[0].last_result, "");
    assert!(!snapshot.running);
    assert_eq!(snapshot.pid, None);

    task.id = id;
    task.enabled = true;
    let before = now();
    assert_eq!(save(&task).unwrap(), id);
    let after = now();
    let next = Observer::open().unwrap().list().unwrap().tasks[0]
        .next_run
        .unwrap();
    assert!((before + 300_000..=after + 300_000).contains(&next));

    // 新周期和旧周期不同，防止重算时间恰好仍在同一毫秒而误过。
    task.interval = 7;
    assert_eq!(crate::save(&task).unwrap(), id);
    let snapshot = crate::list().unwrap();
    assert_eq!(snapshot.tasks[0].task.interval, 7);
    assert_eq!(snapshot.tasks[0].next_run, Some(next));

    crate::set_enabled(id, false).unwrap();
    assert_eq!(
        Observer::open().unwrap().list().unwrap().tasks[0].next_run,
        None
    );
    set_enabled(id, false).unwrap();
    let before = now();
    set_enabled(id, true).unwrap();
    let after = now();
    let reenabled = Observer::open().unwrap().list().unwrap().tasks[0]
        .next_run
        .unwrap();
    assert!(reenabled >= next, "停用后重新启用重新计算下次运行");
    assert!((before + 420_000..=after + 420_000).contains(&reenabled));
    set_enabled(id, true).unwrap();
    assert_eq!(
        Observer::open().unwrap().list().unwrap().tasks[0]
            .next_run
            .unwrap(),
        reenabled,
        "已启用时重复启用不改下次运行"
    );

    assert!(set_enabled(999_999, true).is_err());
    let mut ghost = task.clone();
    ghost.id = 999_999;
    assert!(save(&ghost).is_err(), "更新不存在任务必须失败");
    assert!(delete(999_999).is_err());

    crate::delete(id).unwrap();
    assert!(crate::list().unwrap().tasks.is_empty());
}

#[test]
fn invalid_save_writes_nothing_and_corrupt_config_errors() {
    let root = TestStateRoot::new();
    let mut bad = task_at(root.path(), "");
    assert!(save(&bad).is_err());
    assert!(Observer::open().unwrap().list().unwrap().tasks.is_empty());

    bad = task_at(root.path(), "正常任务");
    let id = save(&bad).unwrap();
    let db = open().unwrap();
    db.execute("UPDATE tasks SET config='{坏配置' WHERE id=?1", [id])
        .unwrap();
    db.execute("UPDATE tasks SET next_run=1,manual=1 WHERE id=?1", [id])
        .unwrap();
    let other = save(&task_at(root.path(), "正常调度")).unwrap();
    request_run(other).unwrap();
    let starts = poll().unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].task.id, other);
    let snapshot = crate::list().unwrap();
    assert_eq!(snapshot.tasks[0].current_status, "配置损坏");
    assert_eq!(snapshot.tasks[0].next_run, None);
    assert!(request_run(id).is_err());
    assert!(set_enabled(id, true).is_err());
    bad.id = id;
    assert!(save(&bad).is_err(), "过期编辑不能覆盖损坏的配置");
    set_enabled(id, false).unwrap();
    let raw: String = db
        .query_row("SELECT config FROM tasks WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    assert_eq!(raw, "{坏配置");
    assert_eq!(
        raw_one(&db, "SELECT manual FROM tasks WHERE id=?1", id),
        Some(0)
    );
    delete(id).unwrap();
    assert_eq!(crate::list().unwrap().tasks[0].task.id, other);
}

 #[test]
 fn malformed_schedule_columns_isolate_only_their_own_tasks() {
     let root = TestStateRoot::new();
     let db = open().unwrap();
     let mut broken = Vec::new();
     for field in ["enabled='坏'", "next_run=0.5", "manual=x'01'", "running_run='坏'", "stop=2"] {
         let id = save(&task_at(root.path(), field)).unwrap();
         db.execute("UPDATE tasks SET manual=1,next_run=1 WHERE id=?1", [id]).unwrap();
         db.execute(&format!("UPDATE tasks SET {field} WHERE id=?1"), [id]).unwrap();
         broken.push(id);
     }
     let manual = save(&task_at(root.path(), "手动")).unwrap();
     let due = save(&task_at(root.path(), "周期")).unwrap();
     request_run(manual).unwrap();
     db.execute("UPDATE tasks SET next_run=1 WHERE id=?1", [due]).unwrap();
     let mut started: Vec<_> = poll().unwrap().into_iter().map(|s| s.task.id).collect();
     started.sort_unstable();
     assert_eq!(started, [manual, due]);
     let snapshot = crate::list().unwrap();
     assert_eq!(snapshot.tasks.len(), broken.len() + 2);
     for entry in &snapshot.tasks[..broken.len()] {
         assert_eq!(entry.current_status, "配置损坏");
         assert_eq!(entry.next_run, None);
     }
     for id in broken {
         assert!(request_run(id).is_err());
         set_enabled(id, false).unwrap();
         assert!(request_run(id).is_err());
         assert!(set_enabled(id, true).is_err());
         assert!(history(&db, id).unwrap().is_empty());
         delete(id).unwrap();
     }
 }

 #[test]
 fn malformed_plan_during_execution_preserves_result_and_does_not_block_recovery() {
     let root = TestStateRoot::new();
     let id = save(&task_at(root.path(), "运行中")).unwrap();
     request_run(id).unwrap();
     let start = poll().unwrap().pop().unwrap();
     let db = open().unwrap();
     db.execute("UPDATE tasks SET next_run=1.5 WHERE id=?1", [id]).unwrap();
     assert!(delete(id).is_err());
     finish(id, start.run_id, start.started, now(), "成功", Some(0)).unwrap();
     recover().unwrap();
     assert_eq!(history(&db, id).unwrap()[0].status, "成功");
     assert_eq!(crate::list().unwrap().tasks[0].current_status, "配置损坏");
     delete(id).unwrap();
 }

#[test]
fn corrupt_period_does_not_block_recovery_or_erase_history() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "旧配置");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let run = poll().unwrap().pop().unwrap();
    LogWriter::new(run.run_id)
        .unwrap()
        .write(b"tail", b"", true)
        .unwrap();
    let db = open().unwrap();
    task.interval = 0;
    db.execute(
        "UPDATE tasks SET next_run=1,config=?1 WHERE id=?2",
        params![serde_json::to_string(&task).unwrap(), id],
    )
    .unwrap();
    recover().unwrap();
    assert!(poll().unwrap().is_empty());
    set_enabled(id, false).unwrap();
    let history = history(&db, id).unwrap();
    assert_eq!(history[0].status, "中断");
    assert!(history[0].truncated);
    assert_eq!(read_log(&db, run.run_id).unwrap().stdout, "tail");
}

#[test]
fn deleted_legacy_identity_never_targets_a_replacement() {
    let root = TestStateRoot::new();
    let old = legacy_database();
    insert_legacy_task(&old, 57, "原任务", "echo ok", root.path());
    drop(old);
    let stale = crate::list().unwrap().tasks.remove(0).task;
    delete(stale.id).unwrap();
    let replacement = save(&task_at(root.path(), "新任务")).unwrap();
    assert_ne!(replacement, stale.id);
    assert!(save_edit(&stale, false).is_err());
    assert_eq!(crate::list().unwrap().tasks[0].task.name, "新任务");
    delete(replacement).unwrap();
    assert!(save(&task_at(root.path(), "再次新增")).unwrap() > replacement);
}

#[test]
fn duplicate_environment_is_rejected_only_on_save() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "已有配置");
    let id = save(&task).unwrap();
    task.environment.insert("Path".into(), "one".into());
    task.environment.insert("PATH".into(), "two".into());
    assert!(save(&task).is_err());
    let db = open().unwrap();
    db.execute(
        "UPDATE tasks SET config=?1,next_run=1 WHERE id=?2",
        params![serde_json::to_string(&task).unwrap(), id],
    )
    .unwrap();
    let start = poll().unwrap().pop().unwrap();
    assert_eq!(start.task.environment, task.environment);
    assert!(save_edit(&start.task, false)
        .unwrap_err()
        .contains("环境变量"));
}

#[test]
fn terminal_log_reads_the_published_file_after_observing_completion() {
    let root = TestStateRoot::new();
    let id = save(&task_at(root.path(), "发布输出")).unwrap();
    request_run(id).unwrap();
    let start = poll().unwrap().pop().unwrap();
    let mut writer = LogWriter::new(start.run_id).unwrap();
    writer.write(b"old", b"", false).unwrap();
    let db = open().unwrap();
    let log = read_log_with(&db, start.run_id, |path| {
        let file = File::open(path)?;
        writer.write(b"final", b"", false).unwrap();
        finish(
            id,
            start.run_id,
            start.started,
            start.started + 1,
            "成功",
            Some(0),
        )
        .unwrap();
        Ok(file)
    })
    .unwrap();
    assert_eq!(log.stdout, "old");
    assert_eq!(log.record.status, "运行中");
    let final_log = read_log(&db, start.run_id).unwrap();
    assert_eq!(final_log.record.status, "成功");
    assert_eq!(final_log.stdout, "final");
}

#[test]
fn running_task_cannot_be_deleted_or_restarted_until_execution_finishes() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "手动任务");
    task.enabled = false;
    let id = crate::save(&task).unwrap();
    assert_eq!(
        crate::stop_run(id, 1).unwrap_err(),
        "原执行已结束，请刷新后查看当前状态"
    );
    crate::run_now(id).unwrap();
    assert_eq!(crate::run_now(id).unwrap_err(), "任务正在运行或等待执行");
    assert_eq!(crate::run_now(999_999).unwrap_err(), "定时任务不存在");

    let mut starts = poll().unwrap();
    assert_eq!(starts.len(), 1);
    let start = starts.pop().unwrap();
    assert_eq!(start.task.id, id);
    assert_eq!(crate::run_now(id).unwrap_err(), "任务正在运行或等待执行");
    assert_eq!(
        crate::delete(id).unwrap_err(),
        "任务正在运行，请先停止本次执行"
    );
    assert_eq!(crate::history(id).unwrap()[0].status, "运行中");
    assert!(
        !stop_requested(id, start.run_id).unwrap(),
        "拒绝删除不能暗中请求取消"
    );

    crate::stop_run(id, start.run_id).unwrap();
    assert!(stop_requested(id, start.run_id).unwrap());
    assert_eq!(
        crate::delete(id).unwrap_err(),
        "任务正在运行，请先停止本次执行",
        "发出停止请求不等于执行已停止"
    );
    finish(
        id,
        start.run_id,
        start.started,
        start.started,
        "已停止",
        None,
    )
    .unwrap();
    crate::run_now(id).unwrap();
    let next = poll().unwrap().pop().unwrap();
    assert!(crate::stop_run(id, start.run_id).is_err());
    assert!(!stop_requested(id, next.run_id).unwrap());
    crate::stop_run(id, next.run_id).unwrap();
    assert!(stop_requested(id, next.run_id).unwrap());
    finish(id, next.run_id, next.started, next.started, "已停止", None).unwrap();
    crate::delete(id).unwrap();
    assert!(crate::list().unwrap().tasks.is_empty());
}

#[test]
fn stale_editor_preserves_live_enable_state_but_explicit_toggle_applies() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "配置编辑");
    task.id = save(&task).unwrap();
    set_enabled(task.id, false).unwrap();
    task.command = "echo new".into();
    save_edit(&task, false).unwrap();
    let saved = crate::list().unwrap().tasks.pop().unwrap();
    assert!(!saved.task.enabled);
    assert_eq!(saved.task.command, "echo new");
    assert!(saved.next_run.is_none());
    save_edit(&task, true).unwrap();
    let saved = crate::list().unwrap().tasks.pop().unwrap();
    assert!(saved.task.enabled);
    assert!(saved.next_run.is_some());
}

#[test]
fn finishing_after_busy_tick_skips_it_without_a_poll_during_execution() {
    let root = TestStateRoot::new();
    let id = save(&task_at(root.path(), "忙时跳过")).unwrap();
    request_run(id).unwrap();
    let start = poll().unwrap().pop().unwrap();
    let due = start.started - 1;
    let db = open().unwrap();
    db.execute("UPDATE tasks SET next_run=?1 WHERE id=?2", params![due, id])
        .unwrap();
    finish(id, start.run_id, start.started, start.started + 1, "成功", Some(0)).unwrap();
    assert!(poll().unwrap().is_empty());
    let task = crate::list().unwrap().tasks.pop().unwrap();
    assert_eq!(task.next_run, Some(due + 300_000));
    assert_eq!(crate::history(id).unwrap().len(), 1);
}

#[test]
fn claiming_an_empty_directory_records_the_effective_snapshot() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "实际目录");
    task.working_directory.clear();
    task.id = save(&task).unwrap();
    request_run(task.id).unwrap();
    let run = poll_in(&mut open_poll().unwrap(), || Ok(root.path().to_path_buf()))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(run.inherited_directory.as_deref(), Some(root.path()));
    assert_eq!(crate::read_log(run.run_id).unwrap().record.working_directory, root.path().to_string_lossy());
    assert!(crate::list().unwrap().tasks[0].task.working_directory.is_empty());
}

#[test]
fn history_finish_and_read_log_roundtrip() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "历史任务");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let starts = poll().unwrap();
    assert_eq!(starts.len(), 1);
    let start = &starts[0];
    assert_eq!(start.task.id, id);
    assert_eq!(
        raw_one(
            &open().unwrap(),
            "SELECT running_run FROM tasks WHERE id=?1",
            id
        ),
        Some(start.run_id)
    );

    let mut writer = LogWriter::new(start.run_id).unwrap();
    writer.write(b"hello out", b"hello err", false).unwrap();
    let log = Observer::open().unwrap().read_log(start.run_id).unwrap();
    assert_eq!(log.stdout, "hello out");
    assert_eq!(log.stderr, "hello err");
    assert!(!log.record.truncated);
    let failure = writer.replace(|file| {
        file.write_all(&LOG_FORMAT.to_le_bytes())?;
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
    });
    assert!(failure.is_err());
    let previous = crate::read_log(start.run_id).unwrap();
    assert_eq!(previous.stdout, "hello out");
    assert_eq!(previous.stderr, "hello err");
    assert!(!previous.record.truncated);
    writer.write(b"x", b"y", true).unwrap();
    writer.write(b"x", b"y", true).unwrap();
    let log = Observer::open().unwrap().read_log(start.run_id).unwrap();
    assert_eq!((log.stdout.as_str(), log.stderr.as_str()), ("x", "y"));
    assert!(log.record.truncated, "截断标记与正文同时发布");
    assert!(crate::history(id).unwrap()[0].truncated);
    drop(writer);

    finish(
        id,
        start.run_id,
        start.started,
        start.started + 1_500,
        "成功",
        Some(0),
    )
    .unwrap();
    let history = Observer::open().unwrap().history(id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "成功");
    assert_eq!(history[0].exit_code, Some(0));
    assert_eq!(history[0].duration_ms, Some(1_500));
    assert!(history[0].truncated);
    assert_eq!(history[0].trigger, "手动");
    assert_eq!(history[0].command, "echo ok");
    let snapshot = Observer::open().unwrap().list().unwrap();
    assert_eq!(snapshot.tasks[0].last_result, "成功");
    assert!(!snapshot.tasks[0].running);

    // 无日志文件时读到空输出；记录不存在报错。
    let db = open().unwrap();
    let config = serde_json::to_string(&task).unwrap();
    db.execute(
        "INSERT INTO runs(task_id,started,ended,duration,trigger,status,exit_code,command,directory,config) \
         VALUES(?1,?2,?3,-5,'手动','失败',3,'echo ok','',?4)",
        rusqlite::params![id, start.started, start.started + 10, config],
    )
    .unwrap();
    let bare_id = db.last_insert_rowid();
    drop(db);
    let log = Observer::open().unwrap().read_log(bare_id).unwrap();
    assert_eq!(log.stdout, "");
    assert_eq!(log.stderr, "");
    assert_eq!(log.record.duration_ms, None, "负时长不映射为 u64");
    assert!(Observer::open().unwrap().read_log(999_999).is_err());

    // 损坏日志头：声明的 stdout 长度超过正文。
    let db = open().unwrap();
    db.execute(
        "INSERT INTO runs(task_id,started,trigger,status,command,directory,config) \
         VALUES(?1,?2,'手动','成功','echo ok','',?3)",
        rusqlite::params![id, start.started, config],
    )
    .unwrap();
    let corrupt_id = db.last_insert_rowid();
    drop(db);
    let path = log_path(corrupt_id).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, [100u8, 0, 0, 0, 0, 0, 0, 0, b'a', b'b']).unwrap();
    match Observer::open().unwrap().read_log(corrupt_id) {
        Err(error) => assert_eq!(error, "执行日志损坏"),
        Ok(_) => panic!("损坏日志必须拒绝"),
    }
    // 日志头不足 8 字节。
    std::fs::write(&path, [1u8, 2, 3]).unwrap();
    assert!(Observer::open().unwrap().read_log(corrupt_id).is_err());
}

#[test]
fn decode_log_utf8_lossy() {
    assert_eq!(decode_log(b"hello".to_vec(), false), "hello");
    assert_eq!(decode_log(Vec::new(), false), "");
    assert_eq!(decode_log(vec![0xFF, b'A'], false), "\u{FFFD}A");
    let text = "前完整中文";
    assert_eq!(decode_log_tail(text.as_bytes()[1..].to_vec(), true, true), "完整中文");
    #[cfg(windows)]
    assert_eq!(decode_log(b"ascii".to_vec(), true), "ascii");
}

#[test]
fn recover_interrupts_and_advances_without_creating_a_preset() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "恢复任务");
    let id = save(&task).unwrap();
    let before = now();
    let db = open().unwrap();
    let config = serde_json::to_string(&task).unwrap();
    db.execute(
        "INSERT INTO runs(task_id,started,trigger,status,command,directory,config) \
         VALUES(?1,?2,'周期','运行中','echo ok','',?3)",
        rusqlite::params![id, before - 1_000, config],
    )
    .unwrap();
    let run_id = db.last_insert_rowid();
    db.execute(
        "UPDATE tasks SET running_run=?1,next_run=?2 WHERE id=?3",
        rusqlite::params![run_id, before - 5_000, id],
    )
    .unwrap();
    drop(db);
    let mut writer = LogWriter::new(run_id).unwrap();
    writer
        .write(b"saved stdout", b"saved stderr", false)
        .unwrap();
    let pending_task = save(&Task { enabled: false, ..task_at(root.path(), "旧手动请求") }).unwrap();
    request_run(pending_task).unwrap();
    assert_eq!(crate::list().unwrap().tasks.iter().find(|task| task.task.id == id).unwrap().current_status, "等待恢复");

    let trace = crate::trace_fixture::events(|| recover().unwrap());
    let warning = trace
        .iter()
        .find(|event| event.get("event") == Some("scheduled_run_interrupted"))
        .unwrap();
    assert_eq!(warning.get("run_id"), Some(run_id.to_string().as_str()));
    assert!(warning.get("elapsed_ms").is_some());
    let log = crate::read_log(run_id).unwrap();
    assert_eq!(log.record.status, "中断");
    assert_eq!(log.record.ended_at, None, "重启时间不能冒充结束时间");
    assert_eq!(log.record.duration_ms, None);
    assert_eq!(log.record.exit_code, None);
    assert_eq!(log.stdout, "saved stdout");
    assert_eq!(log.stderr, "saved stderr");
    let snapshot = crate::list().unwrap();
    let recovered = snapshot
        .tasks
        .iter()
        .find(|entry| entry.task.id == id)
        .unwrap();
    assert!(!recovered.running);
    assert!(recovered.next_run.unwrap() > before, "漏跑周期被推进到未来");

    assert_eq!(snapshot.tasks.len(), 2);
    assert!(
        poll().unwrap().is_empty(),
        "恢复后不重放旧手动请求、旧执行或补跑漏过的周期"
    );
    assert!(crate::history(pending_task).unwrap().is_empty());
    request_run(pending_task).unwrap();
    assert_eq!(poll().unwrap().pop().unwrap().task.id, pending_task, "恢复后接受新的手动请求");
    recover().unwrap();
    assert_eq!(crate::list().unwrap().tasks.len(), 2);
    let history = crate::history(id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, run_id);
    assert_eq!(history[0].status, "中断");
}

#[test]
fn polling_reuses_the_connection_until_a_database_error() {
    let _root = TestStateRoot::new();
    let mut db = PollDb::default();
    let create = |conn: &mut Connection| {
        conn.execute_batch("CREATE TEMP TABLE session(value)")
            .map_err(|e| e.to_string())
    };
    let session_count = |conn: &mut Connection| {
        conn.query_row(
            "SELECT count(*) FROM sqlite_temp_schema WHERE name='session'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())
    };
    db.with(create).unwrap();
    assert!(db.poll().unwrap().is_empty());
    assert_eq!(db.with(session_count).unwrap(), 1, "轮询应沿用原连接");
    assert!(db.with(create).is_err(), "同一连接不能重复创建同名临时表");
    assert_eq!(db.with(session_count).unwrap(), 0, "出错后应重新打开连接");
}

#[test]
fn poll_manual_periodic_running_and_disabled() {
    let root = TestStateRoot::new();
    let mut manual = task_at(root.path(), "手动触发");
    manual.enabled = false;
    let manual_id = save(&manual).unwrap();
    request_run(manual_id).unwrap();

    let periodic = task_at(root.path(), "周期触发");
    let periodic_id = save(&periodic).unwrap();
    let running = task_at(root.path(), "运行中任务");
    let running_id = save(&running).unwrap();
    {
        let db = open().unwrap();
        let past = now() - 1_000;
        db.execute(
            "UPDATE tasks SET next_run=?1 WHERE id=?2",
            rusqlite::params![past, periodic_id],
        )
        .unwrap();
        db.execute(
            "UPDATE tasks SET next_run=?1,running_run=777 WHERE id=?2",
            rusqlite::params![past, running_id],
        )
        .unwrap();
    }

    let starts = poll().unwrap();
    let ids: Vec<i64> = starts.iter().map(|start| start.task.id).collect();
    assert!(ids.contains(&manual_id));
    assert!(ids.contains(&periodic_id));
    assert!(!ids.contains(&running_id), "运行中任务不重复启动");

    assert!(poll().unwrap().is_empty(), "下一轮无到期任务");
    let db = open().unwrap();
    assert_eq!(
        raw_one(&db, "SELECT manual FROM tasks WHERE id=?1", manual_id),
        Some(0)
    );
    let triggers: Vec<String> = db
        .prepare("SELECT trigger FROM runs ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(triggers.contains(&"手动".to_string()));
    assert!(triggers.contains(&"周期".to_string()));
    let running_next = raw_one(&db, "SELECT next_run FROM tasks WHERE id=?1", running_id).unwrap();
    assert!(running_next > now(), "运行中任务到期仍推进下次运行");
}

#[test]
fn poll_retention_keeps_latest_hundred_runs() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "保留任务");
    let id = save(&task).unwrap();
    let config = serde_json::to_string(&task).unwrap();
    let db = open().unwrap();
    let mut first_runs = Vec::new();
    for offset in 0..105 {
        db.execute(
            "INSERT INTO runs(task_id,started,ended,duration,trigger,status,command,directory,config) \
             VALUES(?1,?2,?2,0,'手动','成功','echo ok','',?3)",
            rusqlite::params![id, now() - 10_000 + offset, config],
        )
        .unwrap();
        if offset < 2 {
            first_runs.push(db.last_insert_rowid());
        }
    }
    drop(db);
    let blocked = log_path(first_runs[0]).unwrap();
    std::fs::create_dir_all(&blocked).unwrap();
    let removable = log_path(first_runs[1]).unwrap();
    std::fs::write(&removable, b"stale").unwrap();

    request_run(id).unwrap();
    let trace = crate::trace_fixture::events(|| {
        assert_eq!(poll().unwrap().len(), 1);
    });
    let db = open().unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM runs WHERE task_id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 100);
    drop(db);
    assert!(!removable.exists(), "清理其他日志不受一个残留目录影响");
    assert!(blocked.is_dir(), "保留非日志的目录，不递归删除");
    assert!(Observer::open()
        .unwrap()
        .history(id)
        .unwrap()
        .iter()
        .all(|run| !first_runs.contains(&run.id)));
    let warning = trace
        .iter()
        .find(|event| event.get("event") == Some("scheduled_log_cleanup_failed"))
        .unwrap();
    assert_eq!(warning.get("stage"), Some("retention"));
    assert_eq!(
        warning.get("run_id"),
        Some(first_runs[0].to_string().as_str())
    );
    // 模拟阻塞解除后另一份同编号日志仍待清理，重启不依赖再次淘汰记录。
    std::fs::remove_dir(&blocked).unwrap();
    std::fs::write(&blocked, b"stale").unwrap();
    let unrelated = blocked.with_file_name("personal.log");
    std::fs::write(&unrelated, b"keep").unwrap();
    recover().unwrap();
    assert!(!blocked.exists());
    assert!(unrelated.is_file());
}

#[test]
fn stop_requested_matches_running_pair() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "停止查询");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let starts = poll().unwrap();
    let run_id = starts[0].run_id;
    assert!(!stop_requested(id, run_id).unwrap());
    assert!(
        stop_requested(id, run_id + 999).unwrap(),
        "不匹配的运行记录视为已停止"
    );
    assert!(stop_requested(999_999, run_id).unwrap());
    let db = open().unwrap();
    db.execute("UPDATE tasks SET stop=1 WHERE id=?1", [id])
        .unwrap();
    drop(db);
    assert!(stop_requested(id, run_id).unwrap());
}

#[test]
fn finish_only_clears_matching_run() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "完成清理");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let starts = poll().unwrap();
    let run_id = starts[0].run_id;
    finish(id, run_id + 999, starts[0].started, now(), "成功", Some(0)).unwrap();
    assert!(
        !stop_requested(id, run_id).unwrap(),
        "错误 run_id 不清理原运行登记，也不会让原运行停止"
    );
    let observer = Observer::open().unwrap();
    assert_eq!(observer.list().unwrap().tasks[0].current_status, "等待恢复");
    finish(id, run_id, starts[0].started, now(), "失败", None).unwrap();
    let snapshot = observer.list().unwrap();
    assert_eq!(snapshot.tasks[0].current_status, "空闲");
    assert_eq!(snapshot.tasks[0].last_result, "失败");
}

const LEGACY_PRESET_COMMAND: &str = "codeagent -p hello";

fn legacy_database() -> Connection {
    let db = Connection::open(data_dir().unwrap().join("scheduled-tasks.sqlite3")).unwrap();
    db.execute_batch(include_str!("fixtures/legacy_schema.sql")).unwrap();
    db
}

fn legacy_config(id: i64, name: &str, command: &str, directory: &str) -> String {
    serde_json::json!({
        "id": id,
        "name": name,
        "command": command,
        "working_directory": directory,
        "interval": 5,
        "unit": "Minutes",
        "enabled": true,
        "shell": "cmd.exe",
        "environment": {},
        "timeout_seconds": null,
    })
    .to_string()
}

fn insert_legacy_task(db: &Connection, id: i64, name: &str, command: &str, dir: &Path) {
    let config = legacy_config(id, name, command, &dir.to_string_lossy());
    db.execute(
        "INSERT INTO tasks(id,config,enabled,next_run,manual) VALUES(?1,?2,1,1,1)",
        params![id, config],
    )
    .unwrap();
}

fn mark_legacy_builtin(db: &Connection, id: i64, dir: &Path) {
    db.execute(
        "INSERT INTO codeagent_refresh(singleton,task_id,directory) VALUES(1,?1,?2)",
        params![id, dir.to_string_lossy().as_ref()],
    )
    .unwrap();
}

fn insert_legacy_run(
    db: &Connection,
    task_id: i64,
    run_id: i64,
    name: &str,
    stdout: &str,
    stderr: &str,
) -> PathBuf {
    let config = legacy_config(task_id, name, "old command", "old folder");
    db.execute(
        "INSERT INTO runs(id,task_id,started,ended,duration,trigger,status,exit_code,command,directory,config)
         VALUES(?1,?2,1000,1250,250,'手动','成功',0,'old command','old folder',?3)",
        params![run_id, task_id, config],
    )
    .unwrap();
    let logs = data_dir().unwrap().join("scheduled-tasks-logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mut bytes = (stdout.len() as u64).to_le_bytes().to_vec();
    bytes.extend_from_slice(stdout.as_bytes());
    bytes.extend_from_slice(stderr.as_bytes());
    let log = logs.join(format!("{run_id}.log"));
    std::fs::write(&log, &bytes).unwrap();
    log
}

fn assert_legacy_history(task_id: i64, run_id: i64, stdout: &str, stderr: &str) {
    let history = crate::history(task_id).unwrap();
    let run = history.iter().find(|run| run.id == run_id).unwrap();
    assert_eq!(run.task_id, task_id);
    assert_eq!((run.started_at, run.ended_at, run.duration_ms), (1000, Some(1250), Some(250)));
    assert_eq!((run.trigger.as_str(), run.status.as_str(), run.exit_code), ("手动", "成功", Some(0)));
    assert_eq!((run.command.as_str(), run.working_directory.as_str()), ("old command", "old folder"));
    let log = crate::read_log(run_id).unwrap();
    assert_eq!((log.stdout.as_str(), log.stderr.as_str()), (stdout, stderr));
}

#[test]
fn upgrade_recovers_the_tagged_truncation_of_old_completed_runs() {
    let root = TestStateRoot::new();
    let old = legacy_database();
    insert_legacy_task(&old, 7, "历史", "echo ok", root.path());
    insert_legacy_run(&old, 7, 42, "历史", "stdout", "stderr");
    LogWriter::new(42)
        .unwrap()
        .write(b"tail", b"", true)
        .unwrap();
    drop(old);
    assert!(crate::history(7).unwrap()[0].truncated);
    assert!(crate::read_log(42).unwrap().record.truncated);
}

#[test]
fn upgrade_retires_only_the_registered_builtin_before_dispatch() {
    let root = TestStateRoot::new();
    let old = legacy_database();
    insert_legacy_task(&old, 7, "codeagent", LEGACY_PRESET_COMMAND, root.path());
    mark_legacy_builtin(&old, 7, root.path());
    let retired_log = insert_legacy_run(&old, 7, 42, "codeagent", "builtin out", "builtin err");
    let users = [
        (8, 43, "codeagent", "echo ok", "same name out", "same name err"),
        (9, 44, "我的刷新", LEGACY_PRESET_COMMAND, "same command out", "same command err"),
        (10, 45, "codeagent", LEGACY_PRESET_COMMAND, "identical out", "identical err"),
    ];
    for (id, run_id, name, command, stdout, stderr) in users {
        insert_legacy_task(&old, id, name, command, root.path());
        insert_legacy_run(&old, id, run_id, name, stdout, stderr);
    }
    drop(old);

    let mut claimed: Vec<_> = poll()
        .unwrap()
        .into_iter()
        .map(|start| (start.task.id, start.task.name, start.task.command))
        .collect();
    claimed.sort_unstable_by_key(|task| task.0);
    let expected = users.map(|(id, _, name, command, _, _)| {
        (id, name.to_owned(), command.to_owned())
    });
    assert_eq!(claimed, expected, "不能认领旧内置，用户任务仍按原命令执行");
    let visible: Vec<_> = crate::list()
        .unwrap()
        .tasks
        .into_iter()
        .map(|status| status.task.id)
        .collect();
    assert_eq!(visible, [8, 9, 10]);
    assert!(crate::history(7).unwrap().is_empty());
    assert!(!retired_log.exists());
    assert!(crate::run_now(7).is_err());
    for (id, run_id, _, _, stdout, stderr) in users {
        assert_legacy_history(id, run_id, stdout, stderr);
    }
}

#[test]
fn upgrade_retires_builtin_even_when_an_old_log_cannot_be_removed() {
    let root = TestStateRoot::new();
    let old = legacy_database();
    insert_legacy_task(&old, 7, "codeagent", LEGACY_PRESET_COMMAND, root.path());
    mark_legacy_builtin(&old, 7, root.path());
    let log = insert_legacy_run(&old, 7, 42, "codeagent", "old", "stderr");
    drop(old);
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let events = crate::trace_fixture::events(|| {
        assert!(crate::list().unwrap().tasks.is_empty());
    });
    assert!(events.iter().any(|event| event.get("event") == Some("scheduled_log_cleanup_failed")
        && event.get("stage") == Some("retire") && event.get("run_id") == Some("42")));
    assert!(log.is_dir(), "不能递归删除碰巧同名的目录");
    assert!(poll().unwrap().is_empty());
}

#[test]
fn upgrade_preserves_the_builtin_edited_into_a_different_command_and_its_history() {
    let root = TestStateRoot::new();
    let old = legacy_database();
    insert_legacy_task(&old, 7, "codeagent", "echo owned", root.path());
    mark_legacy_builtin(&old, 7, root.path());
    let log_path = insert_legacy_run(&old, 7, 42, "codeagent", "old", "stderr");
    drop(old);

    let edited = Task {
        id: 7,
        command: "echo owned".into(),
        ..task_at(root.path(), "codeagent")
    };
    let visible = crate::list().unwrap().tasks;
    assert_eq!(visible[0].task, edited);
    assert_eq!(crate::history(7).unwrap()[0].id, 42);
    assert_legacy_history(7, 42, "old", "stderr");
    assert!(log_path.is_file());
    assert_eq!(poll().unwrap()[0].task, edited);
}

#[test]
fn first_save_survives_concurrent_database_initialization() {
    // Start with a rollback-journal database to exercise the cold WAL transition under contention.
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "并发初始化");
    let holder = Connection::open(data_dir().unwrap().join("scheduled-tasks.sqlite3")).unwrap();
    holder
        .execute_batch("CREATE TABLE startup_probe(id INTEGER); BEGIN IMMEDIATE;")
        .unwrap();
    assert!(matches!(open_poll(), Err(error) if error == "无法初始化定时任务数据库"));
    let unlock = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        holder.execute_batch("COMMIT;").unwrap();
    });
    let saved = crate::save(&task);
    unlock.join().unwrap();
    assert!(saved.is_ok(), "短时写锁争用不应使保存失败：{saved:?}");
}

#[test]
fn refresh_codeagent_reports_cancellation_before_starting() {
    assert_eq!(
        crate::refresh_codeagent(&|| true).unwrap_err(),
        "CodeAgent 刷新已取消"
    );
}

#[test]
fn unreadable_database_and_log_paths_are_reported_without_losing_committed_history() {
    let root = TestStateRoot::new();
    let db_path = data_dir().unwrap().join("scheduled-tasks.sqlite3");
    std::fs::write(&db_path, b"not sqlite").unwrap();
    assert!(matches!(crate::list(), Err(error) if error == "无法初始化定时任务数据库"));
    std::fs::remove_file(&db_path).unwrap();
    let id = crate::save(&task_at(root.path(), "日志故障")).unwrap();
    crate::run_now(id).unwrap();
    let start = poll().unwrap().pop().unwrap();
    finish(
        id,
        start.run_id,
        start.started,
        start.started,
        "成功",
        Some(0),
    )
    .unwrap();
    let path = log_path(start.run_id).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    assert!(matches!(crate::read_log(start.run_id), Err(error) if error == "无法读取执行日志"));
    assert_eq!(crate::history(id).unwrap()[0].status, "成功");
    let traces = crate::trace_fixture::events(|| {
        assert_eq!(
            crate::delete(id).unwrap_err(),
            "任务已删除，但部分执行日志清理失败"
        );
    });
    let warning = traces
        .iter()
        .find(|event| event.get("event") == Some("scheduled_log_cleanup_failed"))
        .unwrap();
    assert_eq!(warning.get("stage"), Some("delete"));
    assert_eq!(warning.get("task_id"), Some(id.to_string().as_str()));
    assert_eq!(
        warning.get("run_id"),
        Some(start.run_id.to_string().as_str())
    );
    assert!(
        crate::list().unwrap().tasks.is_empty(),
        "删除已提交，残留日志不可让任务复活"
    );
    assert!(crate::history(id).unwrap().is_empty());
}

#[cfg(windows)]
#[test]
fn command_log_accepts_oem_bytes_and_preserves_ascii_suffix() {
    // 0xFF 不构成 UTF-8；OEM 字符依主机代码页可能不同，但 ASCII 后缀必须保留。
    let raw = [0xFF, b'!', b'\n'];
    let text = decode_log(raw.to_vec(), true);
    assert!(text.ends_with("!\n"));
    assert!(text.len() > 2);
}

#[test]
fn disabling_an_existing_task_through_save_clears_its_due_plan() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "启用后停用");
    task.id = crate::save(&task).unwrap();
    open()
        .unwrap()
        .execute("UPDATE tasks SET next_run=1 WHERE id=?1", [task.id])
        .unwrap();
    task.enabled = false;
    assert_eq!(crate::save(&task).unwrap(), task.id);
    assert_eq!(crate::list().unwrap().tasks[0].next_run, None);
    assert!(
        poll().unwrap().is_empty(),
        "停用保存后不再认领已到期计划"
    );
}

#[test]
fn a_created_but_empty_log_is_readable_while_capture_has_not_flushed() {
    let root = TestStateRoot::new();
    let id = crate::save(&task_at(root.path(), "空日志")).unwrap();
    crate::run_now(id).unwrap();
    let start = poll().unwrap().pop().unwrap();
    let writer = LogWriter::new(start.run_id).unwrap();
    let log = crate::read_log(start.run_id).unwrap();
    assert!(log.stdout.is_empty() && log.stderr.is_empty());
    assert_eq!(log.record.status, "运行中");
    drop(writer);
}
