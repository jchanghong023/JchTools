//! 任务入口的路径保护与任务库状态。

use super::*;
use crate::config::DeleteMode;
use crate::control::Context;
use crate::fsutil;
use std::fs;

#[test]
fn quarantine_ancestor_matches_exact_directory_name() {
    assert_eq!(
        quarantine_ancestor(Path::new("/tmp/x/解压失败")),
        Some(Path::new("/tmp/x/解压失败"))
    );
    assert_eq!(
        quarantine_ancestor(Path::new("解压失败")),
        Some(Path::new("解压失败"))
    );
    assert_eq!(
        quarantine_ancestor(Path::new("/tmp/x/解压失败/retry")),
        Some(Path::new("/tmp/x/解压失败"))
    );
    assert!(quarantine_ancestor(Path::new("/tmp/x/解压失败2")).is_none());
    assert!(quarantine_ancestor(Path::new("/tmp/x/其他")).is_none());
    assert!(quarantine_ancestor(Path::new("/")).is_none());
}

#[test]
fn preflight_accepts_plain_root_and_returns_canonical_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let (got, prune) = preflight_root(&root, &Config::default(), None, false).unwrap();
    assert_eq!(got, fs::canonicalize(&root).unwrap());
    assert!(prune.is_none());
}

#[test]
fn preflight_rejects_invalid_config_before_touching_path() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing");
    let mut bad = Config::default();
    bad.exclusions = "../outside".into();
    let err = preflight_root(&missing, &bad, None, false).unwrap_err();
    assert!(format!("{err:#}").contains("排除规则"), "{err:#}");
    let mut bad_depth = Config::default();
    bad_depth.max_depth = 0;
    assert!(preflight_root(&missing, &bad_depth, None, true).is_err());
}

#[test]
fn preflight_rejects_quarantine_roots_and_descendants_only_on_extract_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join(QUARANTINE_DIR_NAME);
    let child = root.join("retry/sub");
    fs::create_dir_all(&child).unwrap();
    for selected in [&root, &child] {
        let err = preflight_root(selected, &Config::default(), None, true).unwrap_err();
        assert!(format!("{err:#}").contains("移出隔离容器"), "{err:#}");
        assert!(
            preflight_root(selected, &Config::default(), None, false).is_ok(),
            "整理仍允许复查实际空目录（C-09）"
        );
    }
    let outside = temp.path().join("解压失败备份");
    fs::create_dir(&outside).unwrap();
    assert!(preflight_root(&outside, &Config::default(), None, true).is_ok());
}

#[test]
fn preflight_rejects_git_root_and_git_descendant() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let err = preflight_root(&repo, &Config::default(), None, false).unwrap_err();
    assert!(format!("{err:#}").contains("项目外"), "{err:#}");
    let deep = repo.join("src/sub");
    fs::create_dir_all(&deep).unwrap();
    let err = preflight_root(&deep, &Config::default(), None, false).unwrap_err();
    assert!(format!("{err:#}").contains("Git"), "{err:#}");
    // .git 为普通文件（worktree 形态）同样是边界。
    let wt = temp.path().join("wt");
    fs::create_dir(&wt).unwrap();
    fs::write(wt.join(".git"), b"gitdir: elsewhere").unwrap();
    assert!(preflight_root(&wt, &Config::default(), None, true).is_err());
}

#[test]
fn preflight_rejects_file_and_missing_roots() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("a.txt");
    fs::write(&file, b"a").unwrap();
    assert!(preflight_root(&file, &Config::default(), None, false).is_err());
    assert!(preflight_root(
        &temp.path().join("missing"),
        &Config::default(),
        None,
        false
    )
    .is_err());
}

#[test]
fn create_task_db_records_root_status_and_holds_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let state = temp.path().join("state");
    let (_guard, job) = create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "analyzing",
    )
    .unwrap();
    assert_eq!(job.db.get::<String>("status").unwrap(), "analyzing");
    assert_eq!(
        job.db.get::<String>("root").unwrap(),
        fsutil::path_string(&root).unwrap()
    );
    assert_eq!(job.db.config().unwrap().theme, Config::default().theme);
    // 锁由返回的守卫持有：同一状态目录第二次建库必须失败。
    assert!(create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "analyzing",
    )
    .is_err());
    drop(_guard);
    assert!(create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "analyzing",
    )
    .is_ok());
}

#[test]
fn record_task_failure_distinguishes_failed_and_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let state = temp.path().join("state");
    let (_guard, mut job) = create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "analyzing",
    )
    .unwrap();
    job.summary.scanned = 7;
    record_task_failure(&mut job, &anyhow::anyhow!("boom"));
    assert_eq!(job.db.get::<String>("status").unwrap(), "failed");
    assert_eq!(job.db.summary().unwrap().scanned, 7);
    job.context.control.cancel();
    record_task_failure(&mut job, &anyhow::anyhow!("stop"));
    assert_eq!(job.db.get::<String>("status").unwrap(), "cancelled");
}

#[test]
fn pending_archive_operations_avoid_history_scans_and_queue_sorts() {
    use rusqlite::StatementStatus;

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(crate::db::SCHEMA).unwrap();
    conn.execute_batch(
        "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<256)
         INSERT INTO archives(rel,fingerprint,depth,state)
         SELECT 'old.zip', n, 0, 'done' FROM history;
         INSERT INTO archives(rel,fingerprint,depth) VALUES
         ('deep.zip','deep',2),('old.zip','replacement',0),('first.zip','first',1),('next.zip','next',1);",
    )
    .unwrap();
    let mut remove = conn
        .prepare("DELETE FROM archives WHERE rel=?1 AND state='pending'")
        .unwrap();
    assert_eq!(remove.execute(["old.zip"]).unwrap(), 1);
    assert_eq!(remove.get_status(StatementStatus::FullscanStep), 0);

    let mut next = conn
        .prepare(
            "SELECT id,rel,depth FROM archives WHERE state='pending' ORDER BY depth,id LIMIT 1",
        )
        .unwrap();
    let rel: String = next.query_row([], |row| row.get(1)).unwrap();
    assert_eq!(rel, "first.zip");
    assert_eq!(next.get_status(StatementStatus::FullscanStep), 0);
    assert_eq!(next.get_status(StatementStatus::Sort), 0);
}

#[test]
fn enqueue_archive_dedupes_pending_row_and_rejects_outside_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let state = temp.path().join("state");
    let (_guard, job) = create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "extracting",
    )
    .unwrap();
    let archive = root.join("pkg.zip");
    fs::write(&archive, b"v1").unwrap();
    enqueue_archive(&job, &archive, 2).unwrap();
    let count = |job: &Job| -> i64 {
        job.db
            .conn
            .query_row("SELECT COUNT(*) FROM archives", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count(&job), 1);
    let (depth, fp1): (i64, String) = job
        .db
        .conn
        .query_row(
            "SELECT depth, fingerprint FROM archives WHERE rel='pkg.zip'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(depth, 2);
    fs::write(&archive, b"v2-longer").unwrap();
    enqueue_archive(&job, &archive, 3).unwrap();
    assert_eq!(count(&job), 1, "同路径新内容必须替换未处理旧行");
    let (depth, fp2): (i64, String) = job
        .db
        .conn
        .query_row(
            "SELECT depth, fingerprint FROM archives WHERE rel='pkg.zip'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(depth, 3);
    assert_ne!(fp1, fp2);
    let outside = temp.path().join("outside.zip");
    fs::write(&outside, b"x").unwrap();
    assert!(enqueue_archive(&job, &outside, 0).is_err());
    assert_eq!(count(&job), 1);
}

#[test]
fn job_delete_path_permanent_and_keep_accounting() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let state = temp.path().join("state");
    let (_guard, mut job) = create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "applying",
    )
    .unwrap();
    let file = root.join("gone.txt");
    fs::write(&file, b"12345").unwrap();
    let snap = fsutil::snapshot(&file).unwrap();
    let result = job
        .delete_path(&file, Some(&snap), DeleteMode::Permanent, "测试删除", true)
        .unwrap();
    assert_eq!(result, DeleteResult::Permanent);
    assert!(!file.exists());
    assert_eq!(job.summary.deleted, 1);
    assert_eq!(job.summary.permanent_bytes, 5);
    // Keep：只计数跳过，不动磁盘。
    let kept = root.join("kept.txt");
    fs::write(&kept, b"keep").unwrap();
    let result = job
        .delete_path(&kept, None, DeleteMode::Keep, "测试保留", true)
        .unwrap();
    assert_eq!(result, DeleteResult::Kept);
    assert!(kept.exists());
    assert_eq!(job.summary.skipped, 1);
    assert_eq!(job.summary.permanent_bytes, 5);
    // 根外路径必须拒绝且不删。
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, b"out").unwrap();
    assert!(job
        .delete_path(&outside, None, DeleteMode::Permanent, "越界", true)
        .is_err());
    assert!(outside.exists());
}

#[test]
fn job_log_writes_db_row() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let state = temp.path().join("state");
    let (_guard, job) = create_task_db(
        &state,
        &root,
        Config::default(),
        Context::default(),
        "analyzing",
    )
    .unwrap();
    job.log("扫描", "a.txt", "", "提示", "说明", 0).unwrap();
    let n: i64 = job
        .db
        .conn
        .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}
