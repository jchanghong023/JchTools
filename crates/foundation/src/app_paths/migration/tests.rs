use super::*;
use std::{sync::{Arc, Barrier}, thread};

fn sqlite(root: &Path, name: &str, schema: &str) -> Connection {
    let db = Connection::open(root.join(name)).unwrap();
    db.execute_batch(schema).unwrap();
    db
}

fn value(directory: &Path, name: &str, query: &str) -> String {
    Connection::open_with_flags(directory.join(name), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap().query_row(query, [], |row| row.get(0)).unwrap()
}

fn end_legacy_session(root: &Path, name: &str) {
    let removed = LEGACY.lock().unwrap().remove(&root.join(format!(".legacy-{name}.lock")));
    assert!(removed.is_some());
}

#[test]
fn simultaneous_first_access_commits_wal_history_and_its_numbered_log_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old = sqlite(
        root,
        "scheduled-tasks.sqlite3",
        include_str!("../../../../scheduled-tasks/src/storage/fixtures/legacy_schema.sql"),
    );
    old.execute_batch("PRAGMA user_version=7; PRAGMA wal_autocheckpoint=0;").unwrap();
    let preset = r#"{"id":9,"name":"codeagent","command":"codeagent -p hello","working_directory":"fixture","interval":5,"unit":"Minutes","enabled":false,"shell":"cmd.exe","environment":{},"timeout_seconds":null}"#;
    let user = r#"{"id":10,"name":"codeagent","command":"codeagent -p hello","working_directory":"fixture","interval":2,"unit":"Hours","enabled":true,"shell":"cmd.exe","environment":{},"timeout_seconds":60}"#;
    old.execute("INSERT INTO tasks(id, config, enabled) VALUES(9, ?1, 0), (10, ?2, 1)", [preset, user]).unwrap();
    old.execute("INSERT INTO codeagent_refresh(singleton, task_id, directory) VALUES(1, 9, 'fixture')", []).unwrap();
    old.execute(
        "INSERT INTO runs(id, task_id, started, ended, duration, trigger, status, exit_code, command, directory, config)
         VALUES(31, 9, 1000, 1250, 250, '手动', '成功', 0, '南区第六次', 'fixture', ?1),
               (32, 10, 2000, 2500, 500, '周期', '失败', 1, 'codeagent -p hello', 'fixture', ?2)",
        [preset, user],
    ).unwrap();
    fs::create_dir(root.join("scheduled-tasks-logs")).unwrap();
    fs::write(root.join("scheduled-tasks-logs/31.log"), b"\x08\0\0\0\0\0\0\0originallog").unwrap();
    fs::write(root.join("scheduled-tasks-logs/32.log"), b"\x04\0\0\0\0\0\0\0userfailed").unwrap();
    fs::write(root.join("scheduled-tasks-logs/mine.txt"), b"outside group").unwrap();
    let results = r#"[{"task_id":10,"run_id":32,"started":2000,"ended":2500,"outcome":"失败","code":1,"launch_failure":null}]"#;
    fs::write(root.join("scheduled-tasks-results.json"), results).unwrap();
    let gate = Arc::new(Barrier::new(2));
    let pair = thread::scope(|scope| {
        let workers = [(), ()].map(|()| {
            let gate = gate.clone();
            scope.spawn(move || {
                gate.wait();
                group_dir(root, Group::ScheduledTasks).unwrap()
            })
        });
        workers.map(|w| w.join().unwrap())
    });
    let target = &pair[0];
    assert_eq!(target, &pair[1]);
    assert_ne!(target, root);
    assert_eq!(read_group_dir(root, Group::ScheduledTasks).unwrap(), *target);
    assert_eq!(
        value(target, "scheduled-tasks.sqlite3",
            "SELECT codeagent_refresh.singleton || ':' || tasks.enabled || ':' || runs.command
             FROM runs JOIN tasks ON tasks.id=runs.task_id
             JOIN codeagent_refresh ON codeagent_refresh.task_id=tasks.id WHERE runs.id=31"),
        "1:0:南区第六次"
    );
    assert_eq!(value(target, "scheduled-tasks.sqlite3", "SELECT CAST(user_version AS TEXT) FROM pragma_user_version"), "7");
    assert_eq!(
        value(target, "scheduled-tasks.sqlite3",
            "SELECT tasks.enabled || ':' || runs.trigger || ':' || runs.status || ':' || runs.exit_code || ':' || runs.command
             FROM runs JOIN tasks ON tasks.id=runs.task_id WHERE runs.id=32 AND tasks.id=10"),
        "1:周期:失败:1:codeagent -p hello"
    );
    assert_eq!(value(target, "scheduled-tasks.sqlite3", "SELECT config FROM tasks WHERE id=10"), user);
    assert_eq!(fs::read(target.join("scheduled-tasks-logs/31.log")).unwrap(), b"\x08\0\0\0\0\0\0\0originallog");
    assert_eq!(fs::read(target.join("scheduled-tasks-logs/32.log")).unwrap(), b"\x04\0\0\0\0\0\0\0userfailed");
    assert!(!target.join("scheduled-tasks-logs/mine.txt").exists());
    assert!(root.join("scheduled-tasks-logs/mine.txt").is_file());
    let pending = target.join("scheduled-tasks-results.json");
    assert_eq!(fs::read_to_string(&pending).unwrap(), results);
    fs::remove_file(&pending).unwrap();
    assert_eq!(group_dir(root, Group::ScheduledTasks).unwrap(), *target);
    assert!(!pending.exists(), "已补写清理的旧结果不能再次迁入");
    old.execute("UPDATE runs SET command='obsolete' WHERE id=31", []).unwrap();
    assert_eq!(
        value(&group_dir(root, Group::ScheduledTasks).unwrap(), "scheduled-tasks.sqlite3",
            "SELECT command FROM runs WHERE id=31"),
        "南区第六次"
    );
    fs::remove_file(target.join("scheduled-tasks.sqlite3")).unwrap();
    assert!(group_dir(root, Group::ScheduledTasks).unwrap_err().contains("未创建空库"));
}

#[test]
fn old_active_writer_and_interrupted_publish_preserve_original_and_retry_after_release() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old = sqlite(
        root,
        "meeting.sqlite3",
        include_str!("../../../../meeting-booking/src/schema.sql"),
    );
    old.execute("UPDATE meeting_state SET task='pending' WHERE id=1", []).unwrap();
    old.execute_batch("BEGIN IMMEDIATE").unwrap();
    old.execute("UPDATE meeting_state SET task='submitted' WHERE id=1", []).unwrap();
    let group = Group::Meeting;
    assert_eq!(read_group_dir(root, group).unwrap(), root);
    assert!(!root.join("data").exists());
    assert_eq!(group_dir(root, group).unwrap(), root);
    assert_eq!(value(root, "meeting.sqlite3", "SELECT task FROM meeting_state"), "pending");
    old.execute_batch("COMMIT").unwrap();
    assert_eq!(group_dir(root, group).unwrap(), root, "仍有旧位置的使用者，不得切换写入");
    end_legacy_session(root, "meeting-booking");
    let target = root.join(group.destination());
    assert_eq!(select(root, group, |stage, destination| {
        assert!(!destination.exists());
        assert_eq!(value(stage, "meeting.sqlite3", "SELECT task FROM meeting_state"), "submitted");
        assert!(stage.join(MARKER).is_file());
        Err(io::Error::from(io::ErrorKind::StorageFull))
    }).unwrap(), root);
    assert!(!target.exists());
    assert_eq!(value(root, "meeting.sqlite3", "SELECT task FROM meeting_state"), "submitted");
    end_legacy_session(root, "meeting-booking");

    // 模拟进程在提交前中断，OS 已释放锁但同卷暂存目录还在。
    let stage = target.parent().unwrap().join(".migrate-meeting-booking-v1");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join(MARKER), marker_header(group).replace("state=committed", "state=preparing")).unwrap();
    fs::write(stage.join("meeting.sqlite3"), b"partial copy").unwrap();
    assert_eq!(read_group_dir(root, group).unwrap(), root);
    assert_eq!(group_dir(root, group).unwrap(), target);
    assert_eq!(value(&target, "meeting.sqlite3", "SELECT task FROM meeting_state"), "submitted");
    assert!(!stage.exists());
}

#[test]
fn groups_do_not_select_uncommitted_targets_or_missing_sqlite_with_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // 记录缺失的空目标目录没有业务数据：读取回退到原件，写入丢弃空壳后照常提交。
    fs::create_dir(root.join("config")).unwrap();
    assert_eq!(read_group_dir(root, Group::Config).unwrap(), root);
    assert_ne!(group_dir(root, Group::Config).unwrap(), root);
    fs::remove_dir_all(root.join("config")).unwrap();
    fs::write(root.join("config.sqlite3-wal"), b"orphan transaction").unwrap();
    assert!(group_dir(root, Group::Config).is_err());
    assert!(!root.join("config.sqlite3").exists());
    assert!(!root.join("config").exists());
    assert!(read_group_dir(root, Group::Config).is_err());
    let new_group = group_dir(root, Group::CrossClipboard).unwrap();
    assert_ne!(new_group, root);
    assert!(!new_group.join("cross-clipboard.json").exists());
}

#[test]
fn empty_uncommitted_destination_is_discarded_and_migrated_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let destination = root.join("data/cross-clipboard");
    fs::create_dir_all(&destination).unwrap();
    fs::write(root.join("cross-clipboard.json"), b"last-ack").unwrap();
    // 只剩空目录本身时丢弃后重新迁移，不能永久判为不可用。
    assert_eq!(read_group_dir(root, Group::CrossClipboard).unwrap(), root);
    let selected = group_dir(root, Group::CrossClipboard).unwrap();
    assert_eq!(selected, destination);
    assert_eq!(fs::read(selected.join("cross-clipboard.json")).unwrap(), b"last-ack");
    assert!(selected.join(MARKER).is_file());

    // 有内容但没有迁移记录的目标目录仍属归属不明，不覆盖也不丢弃。
    let other = tempfile::tempdir().unwrap();
    let other_root = other.path();
    let unknown = other_root.join("data/cross-clipboard");
    fs::create_dir_all(&unknown).unwrap();
    fs::write(unknown.join("cross-clipboard.json"), b"unknown").unwrap();
    assert!(group_dir(other_root, Group::CrossClipboard)
        .unwrap_err()
        .contains("目标数据存在但未确认迁移提交"));
    assert_eq!(fs::read(unknown.join("cross-clipboard.json")).unwrap(), b"unknown");
}

#[test]
fn sharing_retry_data_follows_the_usage_database() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let local = "sharing-local-retry.json";
    let pending = "sharing-pending.sqlite3";
    let charge = br#"{"00000000-0000-0000-0000-000000000001":{"day":20261231,"total":7}}"#;
    fs::write(root.join(local), charge).unwrap();
    let _usage = sqlite(root, "sharing-usage.sqlite3", "CREATE TABLE metadata(since TEXT)");
    let receipts = sqlite(root, pending, include_str!("../../../../codeagent/src/sharing/ledger/pending.sql"));
    receipts.execute("INSERT INTO pending VALUES(1, ?1, ?2, 3, 4, 7)", [&[1_u8; 16][..], &[2_u8; 16][..]]).unwrap();
    let selected = group_dir(root, Group::CodeAgentSharing).unwrap();
    assert_ne!(selected, root);
    assert_eq!(fs::read(selected.join(local)).unwrap(), charge);
    assert_eq!(
        value(&selected, pending, "SELECT hex(attempt) FROM pending WHERE remote=1 AND total=7"),
        "01".repeat(16)
    );
    assert_eq!(fs::read(root.join(local)).unwrap(), charge);
}

#[test]
fn config_copies_preferences_but_not_a_launcher_or_non_business_base() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let prefs = root.join("snap-ocr");
    fs::create_dir(&prefs).unwrap();
    fs::write(prefs.join("settings.json"), br#"{"hotkey":"Ctrl+Shift+O"}"#).unwrap();
    fs::write(prefs.join("launcher.json"), b"existing installation pointer").unwrap();
    let configuration = sqlite(root, "config.sqlite3", crate::xberg_settings::APP_SETTINGS_SCHEMA);
    configuration.execute("INSERT INTO app_settings VALUES('theme','dark')", []).unwrap();
    assert_eq!(read_group_dir(root, Group::Config).unwrap(), root);
    let selected = group_dir(root, Group::Config).unwrap();
    assert_eq!(value(&selected, "config.sqlite3", "SELECT value FROM app_settings WHERE key='theme'"), "dark");
    assert_eq!(fs::read(selected.join("snap-ocr/settings.json")).unwrap(), br#"{"hotkey":"Ctrl+Shift+O"}"#);
    assert!(!selected.join("snap-ocr/launcher.json").exists());
    assert!(prefs.join("launcher.json").exists());
}

#[test]
fn unknown_staging_and_invalid_business_inputs_are_not_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let group = Group::Config;
    let stage = root.join(".migrate-config-v1");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("user.txt"), b"keep").unwrap();
    assert!(group_dir(root, group).unwrap_err().contains("归属不明"));
    assert_eq!(fs::read(stage.join("user.txt")).unwrap(), b"keep");
    fs::remove_dir_all(&stage).unwrap();
    let _wrong_database = sqlite(root, "config.sqlite3", "CREATE TABLE unrelated(text_value TEXT);");
    assert!(group_dir(root, group).unwrap_err().contains("缺少已知业务表"));
    assert!(!root.join(group.destination()).exists());
    fs::create_dir(root.join("scheduled-tasks-logs")).unwrap();
    assert!(group_dir(root, Group::ScheduledTasks).unwrap_err().contains("缺少业务数据库"));
}

#[test]
fn legacy_file_writer_delays_copy_until_all_fallback_users_release() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let group = Group::CrossClipboard;
    fs::write(root.join("cross-clipboard.json"), b"last-ack").unwrap();
    let writer = lock_file(&root.join("cross-clipboard.lock"), true).unwrap();
    writer.lock().unwrap();
    assert_eq!(group_dir(root, group).unwrap(), root);
    fs::write(root.join("cross-clipboard.json"), b"new-ack").unwrap();
    drop(writer);
    assert_eq!(group_dir(root, group).unwrap(), root);
    end_legacy_session(root, "cross-clipboard");
    let selected = group_dir(root, group).unwrap();
    assert_ne!(selected, root);
    assert_eq!(fs::read(selected.join("cross-clipboard.json")).unwrap(), b"new-ack");
}

#[test]
fn invalid_task_database_blocks_commit_and_allows_retry_after_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let task = root.join("tasks/old");
    let database = task.join("task.sqlite3");
    fs::create_dir_all(&database).unwrap();
    fs::write(database.join("original"), b"keep").unwrap();
    fs::create_dir(root.join("tasks/unrelated")).unwrap();
    let group = Group::FileTasks;
    let error = group_dir(root, group).unwrap_err();
    assert!(error.contains("task.sqlite3"));
    assert!(!root.join(group.destination()).exists());
    assert_eq!(fs::read(database.join("original")).unwrap(), b"keep");

    fs::rename(&database, task.join("saved")).unwrap();
    fs::write(&database, b"invalid sqlite").unwrap();
    assert!(group_dir(root, group).unwrap_err().contains("task.sqlite3"));
    assert!(!root.join(group.destination()).exists());
    assert_eq!(fs::read(&database).unwrap(), b"invalid sqlite");

    fs::remove_file(&database).unwrap();
    drop(sqlite(
        &task,
        "task.sqlite3",
        include_str!("../../../../file-core/src/schema.sql"),
    ));
    let target = group_dir(root, group).unwrap();
    assert!(target.join("tasks/old/task.sqlite3").is_file());
    assert!(!target.join("tasks/unrelated").exists());
}

#[test]
fn file_task_snapshot_preserves_plan_ids_and_does_not_move_user_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let task = root.join("tasks/20261220T142001-2b19ee06-ad01-43a0-aa5c-efa77fd934c0");
    fs::create_dir_all(&task).unwrap();
    let old = sqlite(
        &task,
        "task.sqlite3",
        include_str!("../../../../file-core/src/schema.sql"),
    );
    old.execute(
        "INSERT INTO actions(id,kind,source,body,selected,state)
         VALUES(23,'move','input.txt','verified plan',1,'unconfirmed')",
        [],
    ).unwrap();
    fs::write(task.join("notes.txt"), b"user file").unwrap();
    let target = group_dir(root, Group::FileTasks).unwrap();
    let moved = target.join("tasks").join(task.file_name().unwrap());
    assert_eq!(value(&moved, "task.sqlite3", "SELECT state FROM actions WHERE id=23"), "unconfirmed");
    assert!(!moved.join("notes.txt").exists());
    assert_eq!(fs::read(task.join("notes.txt")).unwrap(), b"user file");
}
