use super::cleanup::final_empty_cleanup;
use super::hash::hash_candidates;
use super::test_support::Fixture;
use super::*;
use jchtools_file_core::{hash_cache::HashCache, model::Snapshot};
use std::{fs, sync::atomic::Ordering};

#[test]
fn terminal_state_three_way() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    assert_eq!(terminal_state(&Ok(()), &job, 0), "finished");
    job.summary.errors = 1;
    assert_eq!(terminal_state(&Ok(()), &job, 0), "failed");
    assert_eq!(
        terminal_state(&Err(anyhow::anyhow!("boom")), &job, 1),
        "failed"
    );
    job.context.control.cancel();
    assert_eq!(
        terminal_state(&Err(anyhow::anyhow!("boom")), &job, 1),
        "cancelled",
        "取消优先于失败口径"
    );
}

#[test]
fn in_transaction_commits_and_rolls_back() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    in_transaction(&mut job, "test", "test rollback", |job| {
        job.db.set("probe", &"committed")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(job.db.get::<String>("probe").unwrap(), "committed");
    let failed = in_transaction(&mut job, "test", "test rollback", |job| {
        job.db.set("probe2", &"discarded")?;
        anyhow::bail!("step failure");
    });
    assert!(failed.is_err());
    assert!(job.db.get::<String>("probe2").is_err(), "回滚后不得残留");
}

#[test]
fn apply_without_task_database_is_refused_without_creating_one() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("not-a-task");
    fs::create_dir(&directory).unwrap();
    let error = apply(&directory, TaskContext::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("没有 task.sqlite3"),
        "{error:#}"
    );
    assert!(
        !directory.join("task.sqlite3").exists(),
        "拒绝的目录不得被悄悄变成空任务库"
    );
}

#[test]
fn recompute_rejects_non_ready_task() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), b"payload").unwrap();
    let state = temp.path().join("state");
    let task = prepare_at(&root, Config::default(), TaskContext::default(), &state).unwrap();
    {
        let db = Database::open(&task.directory).unwrap();
        db.set("status", &"finished").unwrap();
    }
    let error = recompute_plan(&task.directory).unwrap_err();
    assert!(format!("{error:#}").contains("待确认状态"), "{error:#}");
}

#[test]
fn dir_recheck_empty_matches_disk_reality() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let empty = root.join("empty");
    let nonempty = root.join("nonempty");
    fs::create_dir_all(&empty).unwrap();
    fs::create_dir_all(&nonempty).unwrap();
    fs::write(nonempty.join("f.txt"), b"x").unwrap();
    let file = root.join("plain.txt");
    fs::write(&file, b"x").unwrap();
    let task = prepare_at(&root, Config::default(), TaskContext::default(), &temp.path().join("state")).unwrap();
    assert_eq!(task.summary.planned_empty, 2);
    let db = Database::open_existing(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    for action in actions {
        if action.kind == ActionKind::Move {
            db.set_selected(action.id, false).unwrap();
        }
    }
    recompute_plan(&task.directory).unwrap();
    apply(&task.directory, TaskContext::default()).unwrap();
    assert!(!root.join("missing").exists());
    assert_eq!(fs::read(file).unwrap(), b"x");
    assert!(!empty.exists());
    assert!(nonempty.join("f.txt").is_file());
}

#[test]
fn final_cleanup_removes_empty_chains_but_keeps_git_tree_and_files() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    let root = &fixture.root;
    fs::create_dir_all(root.join("a/b/c")).unwrap();
    fs::create_dir_all(root.join("keep")).unwrap();
    fs::write(root.join("keep/file.txt"), b"x").unwrap();
    fs::create_dir_all(root.join("proj/.git")).unwrap();
    fs::write(root.join("proj/.git/HEAD"), b"ref").unwrap();
    fs::create_dir_all(root.join("proj/empty-sub")).unwrap();
    final_empty_cleanup(&mut job, None).unwrap();
    assert_eq!(
        job.context.control.organizer_progress(),
        Some(jchtools_file_core::control::OrganizerProgress::EmptyCleanup { deleted: 3 })
    );
    assert!(!root.join("a").exists(), "实空目录链应自底向上删除");
    assert!(root.join("keep/file.txt").is_file());
    assert!(
        root.join("proj/empty-sub").is_dir(),
        "Git 项目整树排除，树内空目录不得清理"
    );
    assert!(root.is_dir(), "选定根本身绝不删除");
}

#[test]
fn hash_candidates_deactivates_missing_files_without_failing() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    let identity = |value: u64| {
        if cfg!(windows) {
            format!("1:0:{value}")
        } else {
            format!("1:{value}")
        }
    };
    for (index, rel) in ["x/a.txt", "y/a.txt"].into_iter().enumerate() {
        let snapshot = Snapshot {
            size: 4,
            modified_ns: Some(1),
            created_ns: None,
            identity: identity(u64::try_from(index).unwrap() + 1),
            links: 1,
        };
        let name = rel.rsplit('/').next().unwrap();
        job.db.insert_file(rel, name, name, &snapshot).unwrap();
    }
    hash_candidates(&mut job).unwrap();
    assert_eq!(
        job.context.control.organizer_progress(),
        Some(jchtools_file_core::control::OrganizerProgress::Hash { done: 2, total: 2 })
    );
    assert_eq!(job.summary.errors, 2, "两项缺失文件各计一次哈希失败");
    assert!(job.db.file(1).unwrap().hash.is_none());
    let inactive: i64 = job
        .db
        .conn
        .query_row("SELECT count(*) FROM files WHERE active=0", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(inactive, 2, "哈希失败的候选必须停用，不得进入去重");
}

#[test]
fn second_prepare_reuses_cross_run_hash_cache() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b")).unwrap();
    fs::write(root.join("a/report.txt"), b"same-content").unwrap();
    fs::write(root.join("b/report.txt"), b"same-content").unwrap();
    let state = temp.path().join("state");
    let config = Config {
        dedup_other_names: false,
        ..Config::default()
    };
    let first = prepare_at(&root, config.clone(), TaskContext::default(), &state).unwrap();
    assert_eq!(first.summary.planned_delete, 1);
    let context = TaskContext::default();
    let control = context.control.clone();
    let second = prepare_at(&root, config, context, &state).unwrap();
    assert_eq!(second.summary.planned_delete, 1);
    assert_eq!(
        control.read_bytes.load(Ordering::Relaxed),
        0,
        "跨运行缓存命中后不得重读文件内容"
    );
    assert!(state.join("hash-cache.sqlite3").is_file());
}

#[test]
fn cold_hashes_two_hard_links_once_without_deleting_either_link() {
    let fixture = Fixture::new();
    let payload = b"same physical file";
    let first = fixture.write("a/report.txt", payload, 10);
    let alias = fixture.root.join("b/report.txt");
    fs::create_dir(alias.parent().unwrap()).unwrap();
    fs::hard_link(first, alias).unwrap();
    let config = Config { hash_workers: 1, ..Config::default() };
    for expected_read in [u64::try_from(payload.len()).unwrap(), 0] {
        let context = TaskContext::default();
        let task = prepare_at(&fixture.root, config.clone(), context.clone(), &fixture.state).unwrap();
        assert_eq!(context.control.read_bytes.load(Ordering::Relaxed), expected_read);
        assert_eq!(task.summary.planned_delete, 0);
        assert_eq!(task.summary.errors, 0);
        let db = Database::open_existing(&task.directory).unwrap();
        assert_eq!(db.file(1).unwrap().hash, db.file(2).unwrap().hash);
        assert!(db.file(1).unwrap().hash.is_some());
    }
}

#[test]
fn unknown_mtime_misses_persistent_cache_but_uses_full_hash_for_duplicate_group() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    job.db.set("state_dir", &fsutil::path_string(&fixture.state).unwrap()).unwrap();
    fixture.write("old/report.txt", b"same", 10);
    fixture.write("new/report.txt", b"same", 20);
    scan(&mut job, false, &fixture.state, None).unwrap();
    let database = &job.db.conn;
    database.execute("UPDATE files SET mtime=NULL WHERE rel='old/report.txt'", []).unwrap();
    let unknown: String = database.query_row("SELECT identity FROM files WHERE mtime IS NULL", [], |row| row.get(0)).unwrap();
    let cache = HashCache::open(&fixture.state).unwrap();
    cache.store(&[(unknown.clone(), 4, 0, "stale".into())]).unwrap();
    hash_candidates(&mut job).unwrap();
    planner::build(&mut job).unwrap();
    let deletions = job.db.actions_page_filtered(0, 10, Some("delete")).unwrap();
    assert_eq!(deletions.len(), 1);
    assert_eq!(deletions[0].source, "old/report.txt");
    assert_eq!(job.context.control.read_bytes.load(Ordering::Relaxed), 8);
    assert_eq!(cache.lookup(&unknown, 4, 0).unwrap().as_deref(), Some("stale"));
}

#[test]
fn planned_empty_dir_refilled_before_apply_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir_all(root.join("folder")).unwrap();
    fs::write(root.join("a.txt"), b"payload").unwrap();
    let state = temp.path().join("state");
    let task = prepare_at(&root, Config::default(), TaskContext::default(), &state).unwrap();
    assert_eq!(task.summary.planned_empty, 1);
    fs::write(root.join("folder/new.txt"), b"arrived later").unwrap();
    apply(&task.directory, TaskContext::default()).unwrap();
    assert_eq!(
        fs::read(root.join("folder/new.txt")).unwrap(),
        b"arrived later",
        "执行期实空复查不过的目录不得删除"
    );
}

#[test]
fn cache_open_lookup_or_store_failure_keeps_dedup_plan_correct() {
    for (fault, notice) in [
        ("open", "哈希缓存不可用"),
        ("lookup", "哈希缓存读取失败"),
        ("store", "哈希缓存写入失败"),
    ] {
        let fixture = Fixture::new();
        let mut job = fixture.job(Config::default());
        job.db.set("state_dir", &fsutil::path_string(&fixture.state).unwrap()).unwrap();
        let cache_file = fixture.state.join("hash-cache.sqlite3");
        match fault {
            "open" => fs::create_dir(cache_file).unwrap(),
            "lookup" => {
                let conn = rusqlite::Connection::open(cache_file).unwrap();
                conn.execute_batch("CREATE TABLE hash_cache(identity TEXT);").unwrap();
            }
            "store" => {
                drop(HashCache::open(&fixture.state).unwrap());
                let conn = rusqlite::Connection::open(cache_file).unwrap();
                conn.execute_batch(
                    "CREATE TRIGGER cache_read_only BEFORE INSERT ON hash_cache
                     BEGIN SELECT RAISE(ABORT, 'cache storage unavailable'); END;",
                ).unwrap();
            }
            _ => unreachable!(),
        }
        for (id, rel, bytes) in [
            (1, "a/report.txt", b"same"),
            (2, "b/report.txt", b"same"),
            (3, "c/report.txt", b"diff"),
        ] {
            fixture.write(rel, bytes, id * 10);
        }
        scan(&mut job, false, &fixture.state, None).unwrap();
        for (id, rel) in [(1, "a/report.txt"), (2, "b/report.txt"), (3, "c/report.txt")] {
            job.db.conn.execute(
                "UPDATE files SET identity=?1 WHERE rel=?2",
                (if cfg!(windows) { format!("1:0:{id}") } else { format!("1:{id}") }, rel),
            ).unwrap();
        }
        hash_candidates(&mut job).unwrap();
        planner::build(&mut job).unwrap();
        let deletions = job.db.actions_page_filtered(0, 10, Some("delete")).unwrap();
        assert_eq!(deletions.len(), 1, "{fault}");
        assert_eq!(deletions[0].source, "a/report.txt", "{fault}");
        assert_eq!(deletions[0].keeper.as_ref().unwrap().0, "b/report.txt", "{fault}");
        assert_eq!(job.summary.errors, 0, "{fault}");
        assert_eq!(job.context.control.read_bytes.load(Ordering::Relaxed), 12, "{fault}");
        let reason: String = job.db.conn.query_row(
            "SELECT reason FROM events WHERE phase='Hash' AND result='提示'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(reason.contains(notice), "{fault}: {reason}");
    }
}

#[test]
fn cache_never_uses_ambiguous_identity_to_delete_unrelated_file() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    job.db.set("state_dir", &fsutil::path_string(&fixture.state).unwrap()).unwrap();
    drop(HashCache::open(&fixture.state).unwrap());
    fixture.write("a/report.txt", b"abcd", 10);
    fixture.write("b/report.txt", b"efgh", 10);
    scan(&mut job, false, &fixture.state, None).unwrap();
    let snapshot = job.db.file(1).unwrap().snapshot;
    job.db.conn.execute("UPDATE files SET identity='1:0:0'", []).unwrap();
    let conn = rusqlite::Connection::open(fixture.state.join("hash-cache.sqlite3")).unwrap();
    conn.execute(
        "INSERT INTO hash_cache(identity,size,mtime,hash,updated) VALUES(?1,4,?2,'stale',0)",
        rusqlite::params!["1:0:0", snapshot.modified_ns],
    ).unwrap();
    drop(conn);

    hash_candidates(&mut job).unwrap();
    planner::build(&mut job).unwrap();
    assert_eq!(job.summary.planned_delete, 0);
    assert_eq!(job.context.control.read_bytes.load(Ordering::Relaxed), 8);
    assert_ne!(job.db.file(1).unwrap().hash.unwrap(), job.db.file(2).unwrap().hash.unwrap());
}

#[test]
fn cleanup_does_not_delete_empty_content_inside_recorded_state_root() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    let existing = fixture.root.join("keep/empty");
    fs::create_dir_all(&existing).unwrap();
    job.db.set("state_dir", &fsutil::path_string(fixture.temp.path()).unwrap()).unwrap();

    final_empty_cleanup(&mut job, None).unwrap();
    assert!(existing.is_dir(), "状态目录下的空目录仍在保护范围内");
    assert_eq!(job.summary.deleted, 0);
}

#[test]
fn inaccessible_cleanup_root_reports_incomplete_instead_of_success() {
    let fixture = Fixture::new();
    let mut job = fixture.job(Config::default());
    fixture.write_now("keep.txt", b"not disposable");
    let renamed = fixture.temp.path().join("renamed");
    fs::rename(&fixture.root, &renamed).unwrap();

    let error = final_empty_cleanup(&mut job, None).unwrap_err();
    assert!(error.to_string().contains("空目录清理未完成"));
    assert_eq!(job.summary.errors, 1);
    assert_eq!(job.summary.deleted, 0);
    assert_eq!(fs::read(renamed.join("keep.txt")).unwrap(), b"not disposable");
}

#[test]
fn apply_reports_cleanup_failure_for_unreadable_ownership_and_still_cleans_siblings() {
    let fixture = Fixture::new();
    fixture.write_now("ordinary.txt", b"move before cleanup");
    let task = fixture.plan_default();
    let workspace = ".jchtools-work/12345678-1234-1234-1234-123456789abc";
    // 用户数据或损坏标记都可能把 OWNER 变成目录；不能当作普通空目录删除。
    fs::create_dir_all(fixture.root.join(workspace).join("OWNER")).unwrap();
    let payload = fixture.write_now(&format!("{workspace}/content/keep.txt"), b"unique payload");
    fs::create_dir_all(fixture.root.join("independent/empty")).unwrap();

    let error = apply(&task.directory, TaskContext::default()).unwrap_err();
    assert!(error.to_string().contains("空目录清理未完成"));
    let db = Database::open_existing(&task.directory).unwrap();
    assert_eq!(db.get::<String>("status").unwrap(), "failed");
    assert_eq!(db.summary().unwrap().errors, 1);
    assert_eq!(fs::read(fixture.root.join("文档/ordinary.txt")).unwrap(), b"move before cleanup");
    assert_eq!(fs::read(payload).unwrap(), b"unique payload");
    assert!(fixture.root.join(workspace).join("OWNER").is_dir());
    assert!(!fixture.root.join("independent").exists());
    let reason: String = db.conn.query_row(
        "SELECT reason FROM events WHERE phase='清理' AND result='跳过'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(reason.contains("所有权标记不是普通文件"), "{reason}");
}
