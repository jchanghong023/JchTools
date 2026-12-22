use super::{fresh, sample, set_clock, B};
use crate::{store, Phase, Result, Task};

fn stored(t: Task) -> Result<Task> {
    store::modify(|_, current| {
        *current = t.clone();
        Ok(t)
    })
}

fn read_task() -> Result<Task> {
    store::read(&store::connect()?)
}

fn task_with(phase: Phase, account: &str, epoch: &str) -> Task {
    Task {
        id: "job".into(),
        phase,
        account: account.into(),
        epoch: epoch.into(),
        start: B + 3_600_000,
        ..Task::default()
    }
}

#[test]
fn reopening_legacy_store_preserves_unconfirmed_submission() -> Result<()> {
    fresh();
    let root = store::root()?;
    let old = rusqlite::Connection::open(root.join("meeting.sqlite3")).unwrap();
    old.execute_batch(include_str!("../schema.sql")).unwrap();
    let mut task = task_with(Phase::Review, "old-account", "old-epoch");
    task.pending = Some("unconfirmed-id".into());
    let json = serde_json::to_string(&task).unwrap();
    old.execute("UPDATE meeting_state SET task=?1 WHERE id=1", [&json]).unwrap();
    let before = read_task()?;
    assert_eq!((before.id.as_str(), before.phase, before.account.as_str()), ("job", Phase::Review, "old-account"));
    assert_eq!(before.pending.as_deref(), Some("unconfirmed-id"));
    store::modify(|_, current| {
        current.message = "等待核实".into();
        Ok(())
    })?;
    assert_eq!(read_task()?.message, "等待核实");
    assert_eq!(old.query_row("SELECT task FROM meeting_state WHERE id=1", [], |row| row.get::<_, String>(0)).unwrap(), json);
    Ok(())
}

#[test]
fn connect_read_identity_defaults() -> Result<()> {
    fresh();
    let db = store::connect()?;
    assert_eq!(store::read(&db)?.phase, Phase::Idle);
    assert_eq!(store::identity(&db)?, (String::new(), String::new()));
    drop(db);
    assert_eq!(store::account()?, (String::new(), String::new()));
    // 再次连接不重复建表，默认行仍可读。
    let again = store::connect()?;
    assert_eq!(store::read(&again)?.id, "");
    Ok(())
}

#[test]
fn transaction_commits_and_rolls_back() -> Result<()> {
    fresh();
    let mut db = store::connect()?;
    let value = store::transaction(&mut db, |_, t| {
        t.message = "committed".into();
        Ok(42)
    })?;
    assert_eq!(value, 42);
    assert_eq!(store::read(&db)?.message, "committed");

    let failed: Result<()> = store::transaction(&mut db, |_, t| {
        t.message = "rolled back".into();
        Err("custom failure".into())
    });
    assert_eq!(failed, Err("custom failure".to_string()));
    assert_eq!(store::read(&db)?.message, "committed");
    drop(db);

    store::modify(|_, t| {
        t.message = "via modify".into();
        Ok(())
    })?;
    assert_eq!(store::snapshot()?.message, "via modify");
    Ok(())
}

#[test]
fn corrupt_and_missing_rows_report_errors() -> Result<()> {
    fresh();
    {
        let db = store::connect()?;
        db.execute("UPDATE meeting_state SET task='broken' WHERE id=1", [])
            .map_err(|e| e.to_string())?;
        let e = match store::read(&db) {
            Ok(_) => panic!("expected corrupt error"),
            Err(e) => e,
        };
        assert!(e.contains("预约状态损坏"), "{e}");
        assert!(matches!(store::snapshot(), Err(snap_e) if snap_e.contains("预约状态损坏")));
    }
    fresh();
    {
        let db = store::connect()?;
        db.execute("DELETE FROM meeting_state WHERE id=1", [])
            .map_err(|e| e.to_string())?;
        assert!(matches!(store::read(&db), Err(e) if e == store::DB));
        assert_eq!(store::identity(&db), Err(store::DB.to_string()));
    }
    Ok(())
}

#[test]
fn dropped_table_reports_db_error() -> Result<()> {
    fresh();
    let mut db = store::connect()?;
    db.execute_batch("DROP TABLE meeting_state;")
        .map_err(|e| e.to_string())?;
    assert!(matches!(store::read(&db), Err(e) if e == store::DB));
    let result = store::transaction(&mut db, |_, _| Ok(()));
    assert_eq!(result, Err(store::DB.to_string()));
    Ok(())
}

#[cfg(windows)]
#[test]
fn configure_resolve_and_credentials() -> Result<()> {
    fresh();
    assert!(store::configure(Some(("alice", ""))).is_err());
    store::configure(Some((" alice ", "secret-1")))?;
    let (saved, epoch) = store::account()?;
    assert_eq!(saved, "alice");
    assert!(!epoch.is_empty() && uuid::Uuid::parse_str(&epoch).is_ok());
    assert_eq!(
        store::credentials(&epoch)?,
        ("alice".into(), "secret-1".into())
    );
    assert_eq!(
        store::resolve("alice", "")?,
        ("alice".into(), "secret-1".into())
    );
    assert_eq!(store::resolve(" bob ", "pw")?, ("bob".into(), "pw".into()));
    assert_eq!(store::account()?, ("alice".into(), epoch.clone()));
    let mismatch = match store::resolve("bob", "") {
        Ok(_) => panic!("expected mismatch"),
        Err(e) => e,
    };
    assert!(mismatch.contains("请输入密码"), "{mismatch}");
    assert!(store::resolve(" ", "pw").is_err());

    // 换账号后旧 epoch 失效。
    store::configure(Some(("bob", "secret-2")))?;
    let (saved2, epoch2) = store::account()?;
    assert_eq!(saved2, "bob");
    assert_ne!(epoch2, epoch);
    assert!(matches!(store::credentials(&epoch), Err(e) if e.contains("账号已变更")));
    assert_eq!(
        store::credentials(&epoch2)?,
        ("bob".into(), "secret-2".into())
    );

    // 清空后无可用凭据。
    store::configure(None)?;
    assert_eq!(store::account()?.0, "");
    let (_, cleared_epoch) = store::account()?;
    let cleared = match store::credentials(&cleared_epoch) {
        Ok(_) => panic!("expected cleared credentials error"),
        Err(e) => e,
    };
    assert!(cleared.contains("请先在设置页保存"), "{cleared}");
    Ok(())
}

#[cfg(windows)]
#[test]
fn credentials_error_variants() -> Result<()> {
    fresh();
    {
        let db = store::connect()?;
        db.execute(
            "UPDATE meeting_state SET account='alice',secret=X'',epoch='e1' WHERE id=1",
            [],
        )
        .map_err(|e| e.to_string())?;
    }
    let empty = match store::credentials("e1") {
        Ok(_) => panic!("expected empty secret error"),
        Err(e) => e,
    };
    assert!(empty.contains("请先在设置页保存"), "{empty}");
    assert!(matches!(store::credentials("other"), Err(e) if e.contains("账号已变更")));

    {
        let db = store::connect()?;
        db.execute(
            "UPDATE meeting_state SET secret=?1 WHERE id=1",
            rusqlite::params![vec![0u8, 255u8]],
        )
        .map_err(|e| e.to_string())?;
    }
    let garbage = match store::credentials("e1") {
        Ok(_) => panic!("expected dpapi error"),
        Err(e) => e,
    };
    assert!(garbage.contains("无法保护或读取凭据"), "{garbage}");

    let non_utf8 = crate::windows::protect(&[0xff, 0xfe], true)?;
    {
        let db = store::connect()?;
        db.execute(
            "UPDATE meeting_state SET secret=?1 WHERE id=1",
            rusqlite::params![non_utf8],
        )
        .map_err(|e| e.to_string())?;
    }
    let utf8 = match store::credentials("e1") {
        Ok(_) => panic!("expected utf8 error"),
        Err(e) => e,
    };
    assert!(utf8.contains("请重新保存 W3 密码"), "{utf8}");
    Ok(())
}

#[cfg(windows)]
fn active_after_configure(
    phase: Phase,
    account: &str,
    epoch: &str,
    configure_pair: Option<(&str, &str)>,
) -> Result<Task> {
    fresh();
    store::configure(Some(("alice", "pw-1")))?;
    let (_, epoch1) = store::account()?;
    let effective_epoch = if epoch == "current" {
        epoch1.as_str()
    } else {
        epoch
    };
    let mut t = task_with(phase, account, effective_epoch);
    t.message = "keep".into();
    t.auth_blocked = true;
    stored(t)?;
    store::configure(configure_pair)?;
    read_task()
}

#[cfg(windows)]
#[test]
fn configure_same_account_updates_active_task_epoch() -> Result<()> {
    let t = active_after_configure(Phase::Waiting, "", "current", Some(("alice", "pw-2")))?;
    let (_, epoch) = store::account()?;
    assert_eq!(t.account, "alice");
    assert_eq!(t.epoch, epoch);
    assert!(!t.auth_blocked);
    assert_eq!(t.message, "原账号凭据已更新");
    Ok(())
}

#[cfg(windows)]
#[test]
fn configure_other_account_clears_active_task_epoch() -> Result<()> {
    let t = active_after_configure(Phase::Waiting, "alice", "current", Some(("bob", "pw-2")))?;
    assert_eq!(t.account, "alice");
    assert_eq!(t.epoch, "");
    assert_eq!(t.message, "等待恢复原预约账号");
    Ok(())
}

#[cfg(windows)]
#[test]
fn configure_stale_epoch_does_not_restore_account() -> Result<()> {
    let t = active_after_configure(Phase::Waiting, "", "stale", Some(("alice", "pw-2")))?;
    assert_eq!(t.account, "");
    assert_eq!(t.epoch, "");
    assert_eq!(t.message, "等待恢复原预约账号");
    Ok(())
}

#[cfg(windows)]
#[test]
fn configure_leaves_stopping_and_idle_tasks_untouched() -> Result<()> {
    for phase in [Phase::Stopping, Phase::Idle] {
        let t = active_after_configure(phase, "alice", "current", Some(("bob", "pw-2")))?;
        assert_eq!(t.message, "keep", "{phase:?}");
        assert_ne!(t.epoch, "", "{phase:?}");
        assert!(t.auth_blocked, "{phase:?}");
    }
    Ok(())
}

#[test]
fn interrupted_variants() {
    set_clock(B);
    let mut stopping = Task {
        phase: Phase::Stopping,
        pending: Some("k".into()),
        ..Task::default()
    };
    store::interrupted(&mut stopping);
    assert_eq!(stopping.phase, Phase::Stopped);
    assert_eq!(stopping.pending, None);

    let mut expired = Task {
        phase: Phase::Running,
        start: B,
        ..Task::default()
    };
    store::interrupted(&mut expired);
    assert_eq!(expired.phase, Phase::Expired);

    let mut waiting = Task {
        phase: Phase::Waiting,
        start: B + 60_000,
        next: 123,
        message: "keep".into(),
        ..Task::default()
    };
    store::interrupted(&mut waiting);
    assert_eq!(waiting.phase, Phase::Waiting);
    assert_eq!(waiting.next, 123);
    assert_eq!(waiting.message, "keep");

    let mut pending = Task {
        phase: Phase::Running,
        start: B + 60_000,
        pending: Some("k".into()),
        room: "U8 (17)".into(),
        ..Task::default()
    };
    store::interrupted(&mut pending);
    assert_eq!(pending.phase, Phase::Waiting);
    assert_eq!(pending.next, 0);
    assert_eq!(pending.message, "正在恢复预约结果查询");
    assert_eq!(pending.room_id, "17");

    let mut resumed = Task {
        phase: Phase::Review,
        form: sample(),
        start: B + 86_400_000,
        ..Task::default()
    };
    store::interrupted(&mut resumed);
    assert_eq!(resumed.phase, Phase::Waiting);
    assert_eq!(resumed.room_id, "");
    assert!(
        resumed.logs.iter().any(|line| line.contains("计划提交")),
        "{:?}",
        resumed.logs
    );
}

#[test]
fn create_fields_and_owner_mask() -> Result<()> {
    for (name, expected) in [
        ("guest", "***uest"),
        ("ab", "***ab"),
        ("", "***"),
        ("12345", "***2345"),
        ("abcd", "***abcd"),
    ] {
        let t = store::create(sample(), B, "epoch-1", name)?;
        assert_eq!(t.owner, expected, "name {name}");
        assert_eq!(t.epoch, "epoch-1");
        assert_eq!(t.account, name);
        assert_eq!(t.launched, B);
        assert_eq!(t.last, B);
        assert!(uuid::Uuid::parse_str(&t.id).is_ok());
        assert_eq!(t.exe, std::env::current_exe().map_err(|e| e.to_string())?);
        let until_midnight = (t.anchor + 28_800_000).rem_euclid(86_400_000);
        assert_eq!(until_midnight, 0, "anchor {}", t.anchor);
        assert!(t.anchor <= B && B - t.anchor < 86_400_000);
    }
    let mut immediate_form = sample();
    immediate_form.immediate = true;
    let immediate = store::create(immediate_form, B, "e", "guest")?;
    assert_eq!(immediate.next, B);
    assert_eq!(immediate.message, "正在启动");

    let mut invalid = sample();
    invalid.keyword = " ".into();
    assert!(store::create(invalid, B, "e", "guest").is_err());
    Ok(())
}

#[test]
fn start_without_credentials_rejected() {
    fresh();
    set_clock(B);
    let result = store::start(sample(), "");
    assert!(
        matches!(&result, Err(crate::StartError::Operation(e)) if e.contains("请先在设置页保存")),
        "{result:?}"
    );
    let wrong = store::start(sample(), "missing");
    assert!(
        matches!(&wrong, Err(crate::StartError::Operation(e)) if e.contains("账号已变更")),
        "{wrong:?}"
    );
}

#[cfg(windows)]
#[test]
fn start_rejects_invalid_form_and_active_task() -> Result<()> {
    fresh();
    set_clock(B);
    store::configure(Some(("alice", "pw")))?;
    let (_, epoch) = store::account()?;
    let mut invalid = sample();
    invalid.keyword = String::new();
    assert!(store::start(invalid, &epoch).is_err());
    assert_eq!(store::snapshot()?.phase, Phase::Idle);

    stored(task_with(Phase::Waiting, "alice", &epoch))?;
    let active = store::start(sample(), &epoch);
    assert!(
        matches!(&active, Err(crate::StartError::Operation(e)) if e.contains("当前任务尚未结束")),
        "{active:?}"
    );
    assert_eq!(read_task()?.id, "job");
    Ok(())
}

#[cfg(windows)]
#[test]
fn start_rejected_while_leased() -> Result<()> {
    fresh();
    set_clock(B);
    store::configure(Some(("alice", "pw")))?;
    let (_, epoch) = store::account()?;
    let _lease = store::lease()?.ok_or("lease expected")?;
    let result = store::start(sample(), &epoch);
    assert!(
        matches!(&result, Err(crate::StartError::Operation(e)) if e.contains("已有预约正在运行")),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn lease_is_exclusive_and_reacquirable() -> Result<()> {
    fresh();
    {
        let first = store::lease()?.ok_or("first lease expected")?;
        assert!(store::lease()?.is_none());
        drop(first);
    }
    assert!(store::lease()?.is_some());
    Ok(())
}

#[test]
fn stop_and_clear_logs() -> Result<()> {
    fresh();
    set_clock(B);
    let mut t = task_with(Phase::Running, "alice", "e1");
    t.next = 123;
    t.log("line");
    stored(t)?;

    store::stop("other")?;
    let kept = read_task()?;
    // 停止不匹配的任务不改变已保存状态。
    assert_eq!(kept.id, "job");
    assert_eq!(kept.next, 123);
    store::clear_logs("other")?;
    assert_eq!(read_task()?.logs.len(), 1);

    store::stop("job")?;
    let stopping = read_task()?;
    assert_eq!(stopping.phase, Phase::Stopping);
    assert_eq!(stopping.next, 0);
    assert_eq!(stopping.message, "正在停止");

    store::clear_logs("job")?;
    assert!(read_task()?.logs.is_empty());
    Ok(())
}

#[test]
fn running_checks() -> Result<()> {
    fresh();
    set_clock(B);
    {
        let db = store::connect()?;
        db.execute("UPDATE meeting_state SET epoch='e1' WHERE id=1", [])
            .map_err(|e| e.to_string())?;
    }
    let base = task_with(Phase::Running, "alice", "e1");
    stored(base.clone())?;
    assert!(store::running("job", "e1")?);
    assert!(!store::running("other", "e1")?);
    assert!(!store::running("job", "e2")?);

    let mut variant = base.clone();
    variant.epoch = "e2".into();
    stored(variant)?;
    assert!(!store::running("job", "e1")?);

    let mut variant = base.clone();
    variant.phase = Phase::Waiting;
    stored(variant)?;
    assert!(!store::running("job", "e1")?);

    let mut variant = base.clone();
    variant.start = B;
    stored(variant)?;
    assert!(
        !store::running("job", "e1")?,
        "start equals now is not running"
    );

    stored(base)?;
    {
        let db = store::connect()?;
        db.execute("UPDATE meeting_state SET epoch='changed' WHERE id=1", [])
            .map_err(|e| e.to_string())?;
    }
    assert!(!store::running("job", "e1")?);
    Ok(())
}

#[test]
fn snapshot_fresh_task_and_leased_stale_task_are_read_only() -> Result<()> {
    fresh();
    set_clock(B);
    assert_eq!(store::snapshot()?.phase, Phase::Idle);

    let mut fresh_task = task_with(Phase::Waiting, "alice", "e1");
    fresh_task.launched = B;
    stored(fresh_task)?;
    assert_eq!(store::snapshot()?.phase, Phase::Waiting);

    let mut stale = task_with(Phase::Waiting, "alice", "e1");
    stale.launched = 0;
    stored(stale)?;
    let _lease = store::lease()?.ok_or("lease expected")?;
    let snap = store::snapshot()?;
    assert_eq!(snap.phase, Phase::Waiting);
    assert_eq!(snap.launched, 0);
    Ok(())
}
