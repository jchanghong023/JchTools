use super::{execute_plan, execute_planned_moves, recompute_plan, test_support::Fixture};
use jchtools_file_core::{
    config::{Config, DeleteMode},
    fsutil,
    model::{Action, ActionKind},
    task::Job,
};
use std::{fs, sync::atomic::Ordering};

fn add(job: &Job, kind: ActionKind, source: &str, target: Option<&str>, mode: DeleteMode) -> Action {
    let mut action = Action {
        kind,
        source: source.into(),
        target: target.map(str::to_owned),
        mode,
        expected: fsutil::snapshot(&job.root.join(source)).ok(),
        ..Action::default()
    };
    action.id = job.db.add_action(&action).unwrap();
    action
}

#[test]
fn serial_action_settlement_distinguishes_keep_skip_delete_move_and_failure() {
    let fixture = Fixture::new();
    fixture.write_now("retained.txt", b"keep");
    fixture.write_now("occupied/new.txt", b"new since planning");
    fixture.write_now("delete.txt", b"delete");
    fixture.write_now("move.txt", b"move");
    fs::create_dir(fixture.root.join("empty")).unwrap();
    let mut job = fixture.job(Config::default());
    let mut actions = Vec::new();
    for (kind, source, target, mode, state) in [
        (ActionKind::Delete, "retained.txt", None, DeleteMode::Keep, "skipped"),
        (ActionKind::Delete, "delete.txt", None, DeleteMode::Permanent, "done"),
        (ActionKind::Move, "move.txt", Some("文档/move.txt"), DeleteMode::Keep, "done"),
        (ActionKind::EmptyDirectory, "empty", None, DeleteMode::Permanent, "done"),
        (ActionKind::EmptyDirectory, "occupied", None, DeleteMode::Permanent, "skipped"),
        (ActionKind::Move, "retained.txt", None, DeleteMode::Keep, "failed"),
    ] {
        let action = add(&job, kind, source, target, mode);
        actions.push((action, state));
    }
    execute_plan(&mut job, None, &mut "start").unwrap();
    for (action, state) in actions {
        assert_eq!(job.db.action(action.id).unwrap().state, state, "{}", action.source);
    }
    assert_eq!(job.summary.skipped, 2);
    assert_eq!(job.summary.errors, 1);
    assert_eq!(job.summary.permanent_bytes, 6);
    assert_eq!(job.context.control.completed.load(Ordering::Relaxed), 4);
    assert_eq!(fs::read(fixture.root.join("retained.txt")).unwrap(), b"keep");
    assert_eq!(fs::read(fixture.root.join("文档/move.txt")).unwrap(), b"move");
    assert_eq!(fs::read(fixture.root.join("occupied/new.txt")).unwrap(), b"new since planning");
    assert!(!fixture.root.join("empty").exists());
    assert!(!fixture.root.join("delete.txt").exists());
}

#[test]
fn failed_action_batch_does_not_erase_prior_deletion_or_its_audit() {
    let fixture = Fixture::new();
    fixture.write_now("remove.txt", b"planned");
    fixture.write_now("keep.txt", b"keep");
    let mut job = fixture.job(Config::default());
    let delete = add(&job, ActionKind::Delete, "remove.txt", None, DeleteMode::Permanent);
    let keep = add(&job, ActionKind::Delete, "keep.txt", None, DeleteMode::Keep);
    // 旧计划包含一个非法相对移动源；它不能触及任务根外，也不能回滚已生效的动作记录。
    let invalid = add(&job, ActionKind::Move, "../outside.txt", Some("文档/outside.txt"), DeleteMode::Keep);
    let outside = fixture.temp.path().join("outside.txt");
    fs::write(&outside, b"outside scope").unwrap();
    execute_plan(&mut job, None, &mut "start").unwrap_err();
    assert_eq!(job.db.action(delete.id).unwrap().state, "done");
    assert_eq!(job.db.action(keep.id).unwrap().state, "skipped");
    assert_eq!(job.db.action(invalid.id).unwrap().state, "pending");
    let recorded: String = job.db.conn.query_row(
        "SELECT result FROM events WHERE source='remove.txt' ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(recorded, "已永久删除");
    assert_eq!(job.summary.permanent_bytes, 7);
    assert!(!fixture.root.join("remove.txt").exists());
    assert_eq!(fs::read(fixture.root.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(fs::read(outside).unwrap(), b"outside scope");
}

#[test]
fn exchange_with_missing_first_source_still_frees_surviving_payload() {
    let fixture = Fixture::new();
    fixture.write_now("b.txt", b"survives");
    let mut job = fixture.job(Config::default());
    let missing = add(&job, ActionKind::Move, "a.txt", Some("b.txt"), DeleteMode::Keep);
    let survivor = add(&job, ActionKind::Move, "b.txt", Some("a.txt"), DeleteMode::Keep);
    execute_planned_moves(&mut job).unwrap();
    assert_eq!(job.db.action(missing.id).unwrap().state, "failed");
    assert_eq!(job.db.action(survivor.id).unwrap().state, "done");
    assert_eq!(fs::read(fixture.root.join("a.txt")).unwrap(), b"survives");
    assert!(!fixture.root.join("b.txt").exists());
    assert!(!fixture.root.join(".jchtools-work").exists());
}

#[test]
fn legacy_task_recompute_keeps_git_tree_when_cancelled_move_blocks_collection() {
    let fixture = Fixture::new();
    let job = fixture.job(Config::default());
    job.db.set("status", &"ready").unwrap();
    job.db.set("config", &Config::default()).unwrap();
    job.db.set("summary", &jchtools_file_core::model::Summary {
        planned_move: 4,
        planned_git: 1,
        planned_empty: 1,
        ..Default::default()
    }).unwrap();
    let blocker = add(&job, ActionKind::Move, "Git项目集合/repo", Some("backup/repo"), DeleteMode::Keep);
    let project = add(&job, ActionKind::Move, "old/repo", Some("Git项目集合/repo"), DeleteMode::Keep);
    let inbound = add(&job, ActionKind::Move, "note.txt", Some("old/repo/note.txt"), DeleteMode::Keep);
    let cleanup = add(&job, ActionKind::EmptyDirectory, "old", None, DeleteMode::Permanent);
    let unrelated = add(&job, ActionKind::Move, "other.txt", Some("文档/other.txt"), DeleteMode::Keep);
    job.db.set_selected(blocker.id, false).unwrap();
    let task_dir = job.db.directory.clone();
    drop(job);

    assert_eq!(recompute_plan(&task_dir).unwrap(), 3);
    let db = jchtools_file_core::db::Database::open_existing(&task_dir).unwrap();
    for action in [blocker, project, inbound, cleanup] {
        assert!(!db.action(action.id).unwrap().selected, "{}", action.source);
    }
    assert!(db.action(unrelated.id).unwrap().selected);
    let summary = db.summary().unwrap();
    assert_eq!(summary.planned_delete, 0);
    assert_eq!(summary.planned_move, 4);
    let selected = summary.selected_file_actions.unwrap();
    assert_eq!(selected.delete, 0);
    assert_eq!(selected.move_count, 1);

    db.set_selected(unrelated.id, false).unwrap();
    assert_eq!(recompute_plan(&task_dir).unwrap(), 0);
    let selected = db.summary().unwrap().selected_file_actions.unwrap();
    assert_eq!(selected.delete, 0);
    assert_eq!(selected.move_count, 0);
}
