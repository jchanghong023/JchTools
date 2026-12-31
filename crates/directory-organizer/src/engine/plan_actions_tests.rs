#![allow(clippy::many_single_char_names)]

use super::test_support::{base, exists_somewhere, Fixture};
use super::*;
use rusqlite::params;
use std::fs;

// 覆盖 C-01（计划逐项可勾选/取消）
#[test]
fn unselecting_action_preserves_file() {
    let f = Fixture::new();
    f.write("a", b"same", 10);
    f.write("b", b"same", 20);
    let task = f.plan(base());
    let db = Database::open(&task.directory).unwrap();
    let action = db
        .actions_page(0, 10)
        .unwrap()
        .into_iter()
        .find(|action| matches!(action.kind, ActionKind::Delete))
        .expect("存在待取消的去重删除行");
    db.set_selected(action.id, false).unwrap();
    drop(db);
    Fixture::apply(&task);
    assert!(
        exists_somewhere(&f.root, "a") && exists_somewhere(&f.root, "b"),
        "取消勾选的删除不执行，两份文件都随归类保留"
    );
}
// 覆盖 C-17, C-18（回归：已确定删除的重复副本名字执行后腾空，不构成固定占用——
// 幸存者归类不得因此多加一级来源前缀，违反「最少级数」）
#[test]
fn doomed_duplicate_name_does_not_force_source_prefix() {
    let f = Fixture::new();
    f.write("文档/合同.pdf", b"same", 10); // 较旧 → 去重删除，名字将腾空
    f.write("下载/合同.pdf", b"same", 20); // 较新 → 保留者，归类进 文档/
    let task = f.plan(base());
    let db = Database::open(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    let moved = actions
        .iter()
        .find(|a| matches!(a.kind, ActionKind::Move))
        .expect("幸存者的归类移动");
    assert_eq!(
        moved.target.as_deref(),
        Some("文档/合同.pdf"),
        "待删项名字腾空后幸存者直接占用（C-18 最少级数）：{:?}",
        moved.target
    );
    drop(db);
    Fixture::apply(&task);
    assert!(f.root.join("文档/合同.pdf").is_file());
    assert_eq!(fs::read(f.root.join("文档/合同.pdf")).unwrap(), b"same");
}

#[test]
fn cancelling_keeper_move_keeps_duplicate_and_reports_dependency() {
    let fixture = Fixture::new();
    fixture.write("文档/合同.pdf", b"same", 10);
    fixture.write("下载/合同.pdf", b"same", 20);
    let task = fixture.plan_default();
    let db = Database::open_existing(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    let keeper_move = actions.iter().find(|action| action.kind == ActionKind::Move).unwrap();
    let duplicate = actions.iter().find(|action| action.kind == ActionKind::Delete).unwrap();
    db.set_selected(keeper_move.id, false).unwrap();

    recompute_plan(&task.directory).unwrap();
    let deletion = db.action(duplicate.id).unwrap();
    assert!(!deletion.selected);
    assert!(deletion.reason.contains("下载/合同.pdf"));
    assert!(deletion.reason.contains("重新勾选"));
    drop(db);

    let result = Fixture::apply(&task);
    assert_eq!(result.summary.deleted, 0);
    assert_eq!(fs::read(fixture.root.join("文档/合同.pdf")).unwrap(), b"same");
    assert_eq!(fs::read(fixture.root.join("下载/合同.pdf")).unwrap(), b"same");
}

#[test]
fn mandatory_empty_directory_preview_tracks_selection_and_execution() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("文档")).unwrap();
    fixture.write_now("来源/子目录/a.pdf", b"report");
    let task = fixture.plan_default();
    let db = Database::open_existing(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    let movement = actions.iter().find(|action| action.kind == ActionKind::Move).unwrap();
    assert_eq!(task.summary.planned_empty, 2);

    db.set_selected(movement.id, false).unwrap();
    recompute_plan(&task.directory).unwrap();
    assert_eq!(db.summary().unwrap().planned_empty, 1);
    assert!(db.actions_page(0, 100).unwrap().iter().any(|action| {
        action.kind == ActionKind::EmptyDirectory && action.source == "文档" && action.selected
    }));

    db.set_selected(movement.id, true).unwrap();
    recompute_plan(&task.directory).unwrap();
    assert_eq!(db.summary().unwrap().planned_empty, 2);
    Fixture::apply(&task);
    let rows = db.actions_page(0, 100).unwrap();
    for source in ["来源", "来源/子目录"] {
        assert_eq!(rows.iter().find(|action| action.source == source).unwrap().state, "done");
        assert!(!fixture.root.join(source).exists());
    }
    assert_eq!(fs::read(fixture.root.join("文档/a.pdf")).unwrap(), b"report");
}

#[test]
fn dependent_move_and_deletion_require_both_explicit_choices_in_either_order() {
    for deletion_first in [true, false] {
        let f = Fixture::new();
        f.write("文档/report.pdf", b"same", 10);
        f.write("下载/report.pdf", b"same", 20);
        let task = f.plan(base());
        let db = Database::open_existing(&task.directory).unwrap();
        let actions = db.actions_page(0, 100).unwrap();
        let id = |kind| actions.iter().find(|row| row.kind == kind).unwrap().id;
        let delete = id(ActionKind::Delete);
        let movement = id(ActionKind::Move);
        let (first, second) = if deletion_first { (delete, movement) } else { (movement, delete) };
        let choose = |id, selected| {
            db.set_selected(id, selected).unwrap();
            recompute_plan(&task.directory).unwrap();
        };
        choose(first, false);
        assert!(!db.action(second).unwrap().selected);
        choose(first, true);
        assert!(!db.action(first).unwrap().selected && !db.action(second).unwrap().selected);
        choose(first, false);
        choose(second, true);
        assert!(!db.action(first).unwrap().selected && !db.action(second).unwrap().selected);
        choose(first, true);
        assert!(db.action(first).unwrap().selected && db.action(second).unwrap().selected);
        drop(db);
        let result = Fixture::apply(&task);
        // 删除原副本后移动保留件，收尾还会删除已空的下载目录。
        assert_eq!((result.summary.deleted, result.summary.moved), (2, 1));
        assert!(!f.root.join("下载").exists());
        assert_eq!(fs::read(f.root.join("文档/report.pdf")).unwrap(), b"same");
    }
}

// C-01/C-17：撤销占位副本的删除，也撤销依赖它腾名的移动。
#[test]
fn unselecting_duplicate_deletion_keeps_destination_occupied() {
    let f = Fixture::new();
    let existing = f.write("文档/report.pdf", b"same", 10);
    let incoming = f.write("下载/report.pdf", b"same", 20);
    f.write_now("independent.txt", b"independent");
    let task = f.plan(base());
    let db = Database::open_existing(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    let deletion = actions
        .iter()
        .find(|action| action.kind == ActionKind::Delete && action.source == "文档/report.pdf")
        .expect("较旧副本已计划删除");
    let planned_move = actions
        .iter()
        .find(|action| action.kind == ActionKind::Move && action.source == "下载/report.pdf")
        .expect("较新副本已计划归类");
    assert!(planned_move.selected);
    assert_eq!(planned_move.target.as_deref(), Some("文档/report.pdf"));
    db.set_selected(deletion.id, false).unwrap();

    recompute_plan(&task.directory).unwrap();
    let updated_move = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .find(|action| action.id == planned_move.id)
        .expect("更新后的计划仍应显示未勾选的迁入项");
    assert!(
        !updated_move.selected,
        "保留旧副本后不能继续授权迁入同一目标"
    );
    drop(db);

    let result = Fixture::apply(&task);
    assert_eq!(result.summary.errors, 0);
    assert_eq!(result.summary.moved, 1);
    assert_eq!(fs::read(existing).unwrap(), b"same");
    assert_eq!(fs::read(incoming).unwrap(), b"same");
    assert_eq!(
        fs::read(f.root.join("文档/independent.txt")).unwrap(),
        b"independent"
    );
}

// 覆盖 C-17/C-18（归类时移出目标目录的现有文件应先腾出其名称；
// 目标目录的幸存者不得因该项即将移走而多加来源前缀）。
#[test]
fn outgoing_category_item_frees_name_for_incoming_item() {
    let f = Fixture::new();
    // 大文件规则把「文档」中的旧项移到「大文件」，为同名迁入项腾出文档目录中的名称。
    f.write("文档/big.txt", b"old", 10);
    f.write("来源/big.txt", b"n", 20);
    let mut cfg = base();
    cfg.large_files = true;
    cfg.large_threshold_bytes = 2;
    let task = f.plan(cfg);
    let actions = Database::open(&task.directory)
        .unwrap()
        .actions_page(0, 100)
        .unwrap();
    assert!(
        actions.iter().any(|action| {
            matches!(action.kind, ActionKind::Move)
                && action.source == "文档/big.txt"
                && action.target.as_deref() == Some("大文件/big.txt")
        }),
        "原目标目录中的文件应被规划移出：{actions:?}"
    );
    let incoming = actions
        .iter()
        .find(|action| action.source == "来源/big.txt")
        .expect("存在同名迁入项");
    assert_eq!(
        incoming.target.as_deref(),
        Some("文档/big.txt"),
        "移出项执行后释放原名称，迁入项应保持最短名称：{incoming:?}"
    );
    Fixture::apply(&task);
    assert!(f.root.join("大文件/big.txt").is_file());
    assert!(f.root.join("文档/big.txt").is_file());
    assert!(!f.root.join("文档/来源_big.txt").exists());
}

// 覆盖 C-17/C-18：移出项的目标容器被普通文件阻塞时，原名称仍被占用，
// 不能提前腾名并让后续迁入项规划到同一位置。
#[test]
fn blocked_outgoing_category_keeps_its_source_name_occupied() {
    let f = Fixture::new();
    f.write("文档/big.txt", b"old", 10);
    f.write("来源/big.txt", b"n", 20);
    f.write("大文件", b"container occupied", 30);
    let mut cfg = base();
    cfg.large_files = true;
    cfg.large_threshold_bytes = 2;
    let task = f.plan(cfg);
    let actions = Database::open(&task.directory)
        .unwrap()
        .actions_page(0, 100)
        .unwrap();
    let incoming = actions
        .iter()
        .find(|action| action.source == "来源/big.txt")
        .expect("迁入项仍有计划行");
    assert_ne!(
        incoming.target.as_deref(),
        Some("文档/big.txt"),
        "移出项失败后仍占用原名：{actions:?}"
    );
}

// 覆盖 C-01/C-17（取消腾名移动后，依赖该名称的迁入项固定点重算为未勾选）。
#[test]
fn cancelling_outgoing_move_cancels_blocked_incoming_move() {
    let f = Fixture::new();
    f.write("文档/big.txt", b"old", 10);
    f.write("来源/big.txt", b"n", 20);
    let mut cfg = base();
    cfg.large_files = true;
    cfg.large_threshold_bytes = 2;
    let task = f.plan(cfg);
    let db = Database::open(&task.directory).unwrap();
    let actions = db.actions_page(0, 100).unwrap();
    let outgoing = actions
        .iter()
        .find(|action| action.source == "文档/big.txt")
        .expect("存在腾名移动")
        .id;
    db.set_selected(outgoing, false).unwrap();
    drop(db);
    let cancelled = recompute_plan(&task.directory).unwrap();
    assert!(cancelled >= 1, "至少取消被阻挡的迁入项");
    let db = Database::open(&task.directory).unwrap();
    let incoming = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .find(|action| action.source == "来源/big.txt")
        .expect("存在迁入项");
    assert!(!incoming.selected, "原目标名称仍被保留，迁入项必须取消");
    assert!(incoming.reason.contains("文档/big.txt"));
    assert!(incoming.reason.contains("重新勾选"));
    db.set_selected(outgoing, true).unwrap();
    db.set_selected(incoming.id, true).unwrap();
    recompute_plan(&task.directory).unwrap();
    let restored = db.action(incoming.id).unwrap();
    assert!(restored.selected);
    assert!(!restored.reason.contains("重新勾选"));
}

// 覆盖 C-17（移动目标互为源时使用临时暂存完成交换，且不覆盖任一源文件）。
#[test]
fn cyclic_moves_are_staged_without_losing_either_source() {
    let f = Fixture::new();
    f.write("a/one.txt", b"one", 10);
    f.write("b/two.txt", b"two", 20);
    let task = f.plan(base());
    let db = Database::open(&task.directory).unwrap();
    let moves: Vec<_> = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .filter(|action| matches!(action.kind, ActionKind::Move))
        .collect();
    assert!(moves.len() >= 2, "需要两条归类移动构造交换环");
    let first = &moves[0];
    let second = &moves[1];
    let mut first_body = first.clone();
    let mut second_body = second.clone();
    first_body.target = Some(second.source.clone());
    second_body.target = Some(first.source.clone());
    let first_json = serde_json::to_string(&first_body).unwrap();
    let second_json = serde_json::to_string(&second_body).unwrap();
    db.conn
        .execute(
            "UPDATE actions SET target=?1, body=?2 WHERE id=?3",
            params![second.source, first_json, first.id],
        )
        .unwrap();
    db.conn
        .execute(
            "UPDATE actions SET target=?1, body=?2 WHERE id=?3",
            params![first.source, second_json, second.id],
        )
        .unwrap();
    drop(db);
    Fixture::apply(&task);
    assert_eq!(fs::read(f.root.join("a/one.txt")).unwrap(), b"two");
    assert_eq!(fs::read(f.root.join("b/two.txt")).unwrap(), b"one");
    assert!(!task.directory.join("move-stage").exists());
}

// 覆盖 H-03/C-05：用户原有的隐藏目录即使与旧暂存名相同，也属于默认扫描范围。
#[test]
fn user_directory_named_like_move_stage_is_scanned() {
    let f = Fixture::new();
    f.write(".jchtools-move-work/user.txt", b"user data", 10);
    let task = f.plan(base());
    let actions = Database::open(&task.directory)
        .unwrap()
        .actions_page(0, 100)
        .unwrap();
    assert!(
        actions
            .iter()
            .any(|a| a.source == ".jchtools-move-work/user.txt"),
        "用户原有隐藏目录不能因内部暂存名而被静默跳过：{actions:?}"
    );
}
