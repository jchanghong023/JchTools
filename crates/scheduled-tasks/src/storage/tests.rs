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

    // 已启用任务再次保存保留原 next_run。
    assert_eq!(save(&task).unwrap(), id);
    let kept = Observer::open().unwrap().list().unwrap().tasks[0]
        .next_run
        .unwrap();
    assert_eq!(kept, next);

    crate::set_enabled(id, false).unwrap();
    assert_eq!(
        Observer::open().unwrap().list().unwrap().tasks[0].next_run,
        None
    );
    set_enabled(id, false).unwrap();
    set_enabled(id, true).unwrap();
    let reenabled = Observer::open().unwrap().list().unwrap().tasks[0]
        .next_run
        .unwrap();
    assert!(reenabled >= next, "停用后重新启用重新计算下次运行");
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
    drop(db);
    assert!(Observer::open().unwrap().list().is_err());
    assert!(set_enabled(id, false).is_err());
}

#[test]
fn manual_and_stop_flags_and_running_delete_guard() {
    let root = TestStateRoot::new();
    let mut task = task_at(root.path(), "手动任务");
    task.enabled = false;
    let id = save(&task).unwrap();
    assert!(request_stop(id).is_err(), "无运行任务不能停止");
    request_run(id).unwrap();
    assert!(request_run(id).is_err(), "重复立即执行必须拒绝");
    assert!(request_run(999_999).is_err());
    {
        let db = open().unwrap();
        assert_eq!(
            raw_one(&db, "SELECT manual FROM tasks WHERE id=?1", id),
            Some(1)
        );
        db.execute("UPDATE tasks SET running_run=42 WHERE id=?1", [id])
            .unwrap();
    }
    request_stop(id).unwrap();
    {
        let db = open().unwrap();
        assert_eq!(
            raw_one(&db, "SELECT stop FROM tasks WHERE id=?1", id),
            Some(1)
        );
    }
    assert!(delete(id).is_err(), "运行中任务不能删除");
    let db = open().unwrap();
    db.execute("UPDATE tasks SET running_run=NULL WHERE id=?1", [id])
        .unwrap();
    drop(db);
    delete(id).unwrap();
}

#[test]
fn history_finish_and_read_log_roundtrip() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "历史任务");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let starts = poll(|| None).unwrap();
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
    writer.write(b"x", b"y", true).unwrap();
    writer.write(b"x", b"y", true).unwrap();
    let log = Observer::open().unwrap().read_log(start.run_id).unwrap();
    assert!(log.record.truncated, "截断标记必须落库");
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
    #[cfg(windows)]
    assert_eq!(decode_log(b"ascii".to_vec(), true), "ascii");
}

#[test]
fn recover_interrupts_and_advances_and_presets_once() {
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

    let trace = crate::trace_fixture::events(|| recover().unwrap());
    let warning = trace
        .iter()
        .find(|event| event.get("event") == Some("scheduled_run_interrupted"))
        .unwrap();
    assert_eq!(warning.get("run_id"), Some(run_id.to_string().as_str()));
    assert!(warning.get("elapsed_ms").is_some());
    let history = Observer::open().unwrap().history(id).unwrap();
    assert_eq!(history[0].status, "中断");
    let snapshot = Observer::open().unwrap().list().unwrap();
    let recovered = snapshot
        .tasks
        .iter()
        .find(|entry| entry.task.id == id)
        .unwrap();
    assert!(!recovered.running);
    assert!(recovered.next_run.unwrap() > before, "漏跑周期被推进到未来");

    let presets: Vec<_> = snapshot
        .tasks
        .iter()
        .filter(|entry| entry.task.name == "codeagent")
        .collect();
    assert_eq!(presets.len(), 1, "CodeAgent 预置任务恰好一个");
    assert_eq!(presets[0].task.command, REFRESH_COMMAND);
    assert!(presets[0].next_run.is_some());

    recover().unwrap();
    let again = Observer::open().unwrap().list().unwrap();
    assert_eq!(
        again
            .tasks
            .iter()
            .filter(|entry| entry.task.name == "codeagent")
            .count(),
        1,
        "重复恢复不重复建预置任务"
    );
}

#[test]
fn recover_duplicate_name_blocks_preset_creation() {
    let root = TestStateRoot::new();
    let mine = task_at(root.path(), "CodeAgent");
    let id = save(&mine).unwrap();
    recover().unwrap();
    recover().unwrap();
    let db = open().unwrap();
    let null_preset: i64 = db
        .query_row(
            "SELECT count(*) FROM codeagent_refresh WHERE task_id IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(null_preset, 1);
    drop(db);
    let snapshot = Observer::open().unwrap().list().unwrap();
    assert_eq!(snapshot.tasks.len(), 1);
    assert_eq!(snapshot.tasks[0].task.id, id);
    assert!(
        snapshot
            .tasks
            .iter()
            .all(|entry| entry.task.command != REFRESH_COMMAND),
        "已有同名任务时不创建刷新预置任务"
    );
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

    let starts = poll(|| None).unwrap();
    let ids: Vec<i64> = starts.iter().map(|start| start.task.id).collect();
    assert!(ids.contains(&manual_id));
    assert!(ids.contains(&periodic_id));
    assert!(!ids.contains(&running_id), "运行中任务不重复启动");
    assert!(
        starts
            .iter()
            .find(|start| start.task.id == manual_id)
            .map(|start| start.prepare_directory)
            == Some(false),
        "非预置任务不准备目录"
    );

    assert!(poll(|| None).unwrap().is_empty(), "下一轮无到期任务");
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
fn poll_adopts_merge_eligible_refresh() {
    let _root = TestStateRoot::new();
    recover().unwrap();
    let preset_id = Observer::open()
        .unwrap()
        .list()
        .unwrap()
        .tasks
        .into_iter()
        .find(|entry| entry.task.name == "codeagent")
        .unwrap()
        .task
        .id;
    {
        let db = open().unwrap();
        db.execute(
            "UPDATE tasks SET next_run=?1 WHERE id=?2",
            rusqlite::params![now() - 1_000, preset_id],
        )
        .unwrap();
    }
    let starts = poll(|| Some(42_424)).unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].task.id, preset_id);
    assert_eq!(starts[0].started, 42_424, "认领执行沿用原开始时间");
    assert!(starts[0].prepare_directory);
    #[cfg(windows)]
    {
        assert!(starts[0].merge_eligible);
        assert!(starts[0].adopted);
        assert!(still_merge_eligible(preset_id).unwrap());
        assert!(!still_merge_eligible(999_999).unwrap());
        set_enabled(preset_id, false).unwrap();
        assert!(!still_merge_eligible(preset_id).unwrap());
    }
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
        assert_eq!(poll(|| None).unwrap().len(), 1);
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
}

#[test]
fn stop_requested_matches_running_pair() {
    let root = TestStateRoot::new();
    let task = task_at(root.path(), "停止查询");
    let id = save(&task).unwrap();
    request_run(id).unwrap();
    let starts = poll(|| None).unwrap();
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
    let starts = poll(|| None).unwrap();
    let run_id = starts[0].run_id;
    finish(id, run_id + 999, starts[0].started, now(), "成功", Some(0)).unwrap();
    assert!(
        Observer::open().unwrap().list().unwrap().tasks[0].running,
        "错误 run_id 不清理运行登记"
    );
    finish(id, run_id, starts[0].started, now(), "失败", None).unwrap();
    let snapshot = Observer::open().unwrap().list().unwrap();
    assert!(!snapshot.tasks[0].running);
    assert_eq!(snapshot.tasks[0].last_result, "失败");
}

#[test]
fn merge_eligible_requires_every_fixed_field() {
    let _root = TestStateRoot::new();
    let mut task = refresh_task().unwrap();
    let directory = task.working_directory.clone();
    assert!(merge_eligible(&task, Some(&directory)));
    assert!(!merge_eligible(&task, None));
    assert!(!merge_eligible(&task, Some("elsewhere")));
    task.enabled = false;
    assert!(!merge_eligible(&task, Some(&directory)));
    task.enabled = true;
    task.environment.insert("A".into(), "1".into());
    assert!(!merge_eligible(&task, Some(&directory)));
    task.environment.clear();
    task.timeout_seconds = Some(5);
    assert!(!merge_eligible(&task, Some(&directory)));
    task.timeout_seconds = None;
    task.shell = "powershell.exe".into();
    assert!(!merge_eligible(&task, Some(&directory)));
    task.shell = "CMD.EXE".into();
    assert!(
        merge_eligible(&task, Some(&directory)),
        "shell 大小写不敏感"
    );
}

#[test]
fn opens_legacy_preset_and_history_with_their_original_log() {
    let root = TestStateRoot::new();
    let old = Connection::open(root.path().join("scheduled-tasks.sqlite3")).unwrap();
    old.execute_batch(include_str!("../schema.sql")).unwrap();
    let task = task_at(root.path(), "旧预置");
    let json = serde_json::to_string(&task).unwrap();
    old.execute(
        "INSERT INTO tasks(id,config,enabled) VALUES(7,?1,0)",
        [&json],
    ).unwrap();
    old.execute("INSERT INTO codeagent_refresh(singleton,task_id) VALUES(1,7)", []).unwrap();
    old.execute(
        "INSERT INTO runs(id,task_id,started,trigger,status,command,directory,config)
         VALUES(42,7,0,'手动','成功','old command','old folder',?1)",
        [&json],
    ).unwrap();
    let logs = root.path().join("scheduled-tasks-logs");
    std::fs::create_dir(&logs).unwrap();
    let mut bytes = 3_u64.to_le_bytes().to_vec();
    bytes.extend_from_slice(b"oldstderr");
    std::fs::write(logs.join("42.log"), &bytes).unwrap();
    assert!(!crate::list().unwrap().tasks.into_iter().find(|status| status.task.id == 7).unwrap().task.enabled);
    assert_eq!(crate::history(7).unwrap()[0].id, 42);
    let log = crate::read_log(42).unwrap();
    assert_eq!((log.stdout.as_str(), log.stderr.as_str()), ("old", "stderr"));
    assert_eq!(open().unwrap().query_row(
        "SELECT task_id FROM codeagent_refresh WHERE singleton=1", [], |row| row.get::<_, i64>(0)
    ).unwrap(), 7);
    assert_eq!(std::fs::read(logs.join("42.log")).unwrap(), bytes);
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
fn refresh_codeagent_cancelled_or_unreachable_is_false() {
    let _root = TestStateRoot::new();
    assert!(!crate::refresh_codeagent(&|| true));
    assert!(
        !crate::refresh_codeagent(&|| false),
        "后台未运行时不连接、不启动任何东西"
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
    let start = poll(|| None).unwrap().pop().unwrap();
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
        poll(|| None).unwrap().is_empty(),
        "停用保存后不再认领已到期计划"
    );
}

#[test]
fn a_created_but_empty_log_is_readable_while_capture_has_not_flushed() {
    let root = TestStateRoot::new();
    let id = crate::save(&task_at(root.path(), "空日志")).unwrap();
    crate::run_now(id).unwrap();
    let start = poll(|| None).unwrap().pop().unwrap();
    let writer = LogWriter::new(start.run_id).unwrap();
    let log = crate::read_log(start.run_id).unwrap();
    assert!(log.stdout.is_empty() && log.stderr.is_empty());
    assert_eq!(log.record.status, "运行中");
    drop(writer);
}
