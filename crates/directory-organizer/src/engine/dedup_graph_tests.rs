//! C-02 回归：启用副本名、关闭同名时，候选关系必须按连通组处理。
#![allow(clippy::many_single_char_names)]

use super::test_support::Fixture;
use super::*;
use jchtools_file_core::{
    config::{DeleteMode, KeepPolicy},
    control::Context,
};
use std::{fs, sync::atomic::Ordering};

/// 覆盖 C-02/C-03：A/report.txt 与 B/report.txt 仅通过
/// C/report (1).txt 的副本名关系连成一个候选组；同名关系关闭后，
/// 三个同内容文件仍应在连通组中保留一份、删除两份。
#[test]
fn copy_name_bridge_forms_one_candidate_component() {
    let f = Fixture::new();
    // 最旧优先使 A、B 先于桥接项 C 排序；修复前的逐个保留者匹配会错误地同时保留 A、B。
    f.write("A/report.txt", b"same-content", 10);
    f.write("B/report.txt", b"same-content", 20);
    f.write("C/report (1).txt", b"same-content", 30);

    let mut config = Config {
        global_delete: DeleteMode::Permanent,
        dedup_same_name: false,
        dedup_copy_names: true,
        dedup_other_names: false,
        keep_duplicate: KeepPolicy::Oldest,
        ..Config::default()
    };
    // 关闭清理条件，使夹具只检验 C-02 的候选连通组语义。
    config.clean_junk = false;
    config.clean_temp = false;
    config.clean_zero = false;
    config.clean_copy_name = false;

    let context = Context::default();
    let control = context.control.clone();
    let task = prepare_at(&f.root, config, context, &f.state).unwrap();
    assert_eq!(
        task.summary.planned_delete, 2,
        "C-02 候选连通组应保留一份并删除其余两份"
    );
    assert_eq!(
        control.read_bytes.load(Ordering::Relaxed),
        36,
        "副本名桥接连通组的三份文件都需参与哈希（C-12）"
    );
    let db = jchtools_file_core::db::Database::open(&task.directory).unwrap();
    let deletions: Vec<_> = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .filter(|action| matches!(action.kind, jchtools_file_core::model::ActionKind::Delete))
        .collect();
    assert_eq!(deletions.len(), 2);
    assert_eq!(
        deletions
            .iter()
            .map(|action| action.source.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["B/report.txt", "C/report (1).txt"]),
        "C-03：只能删除保留者以外的两个副本"
    );
    assert!(
        deletions.iter().all(|action| {
            action.keeper.as_ref().map(|(rel, _)| rel.as_str()) == Some("A/report.txt")
        }),
        "C-03 保留者必须由最旧时间决胜：{deletions:?}"
    );
}

/// 覆盖 C-03：最短名称按扫描时原始 UTF-16 长度，而非小写折叠后长度决胜。
#[test]
fn shortest_name_uses_original_utf16_length_after_case_fold() {
    let f = Fixture::new();
    f.write("B/aa.txt", b"same-content", 10);
    f.write("long/İ.txt", b"same-content", 11);
    let mut config = Config {
        global_delete: DeleteMode::Permanent,
        dedup_same_name: false,
        dedup_copy_names: false,
        dedup_other_names: true,
        keep_duplicate: KeepPolicy::ShortestName,
        ..Config::default()
    };
    config.clean_junk = false;
    config.clean_temp = false;
    config.clean_zero = false;
    config.clean_copy_name = false;
    let task = prepare_at(&f.root, config, Context::default(), &f.state).unwrap();
    let db = jchtools_file_core::db::Database::open(&task.directory).unwrap();
    let deletions: Vec<_> = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .filter(|action| matches!(action.kind, jchtools_file_core::model::ActionKind::Delete))
        .collect();
    assert_eq!(
        deletions.len(),
        1,
        "同内容二项必须仅删除一份：{deletions:?}"
    );
    assert_eq!(task.summary.planned_delete, 1);
    let deletion = &deletions[0];
    assert_eq!(deletion.source, "B/aa.txt", "原始名称 İ.txt 更短");
    assert_eq!(
        deletion.keeper.as_ref().map(|(rel, _)| rel.as_str()),
        Some("long/İ.txt")
    );
}

/// 覆盖 C-02/C-04：连通组中同一物理文件的既有硬链接不计为待删副本，
/// 另一份独立文件仍按哈希结果删除。
#[test]
fn connected_component_keeps_existing_hardlink_and_deletes_independent_copy() {
    let f = Fixture::new();
    let keeper = f.write("A/report.txt", b"same-content", 10);
    fs::create_dir_all(f.root.join("B")).unwrap();
    fs::hard_link(&keeper, f.root.join("B/report.txt")).unwrap();
    f.write("C/report (1).txt", b"same-content", 12);
    let mut config = Config {
        global_delete: DeleteMode::Permanent,
        dedup_same_name: false,
        dedup_copy_names: true,
        dedup_other_names: false,
        keep_duplicate: KeepPolicy::ShortestName,
        ..Config::default()
    };
    config.clean_junk = false;
    config.clean_temp = false;
    config.clean_zero = false;
    config.clean_copy_name = false;
    let task = prepare_at(&f.root, config, Context::default(), &f.state).unwrap();
    let db = jchtools_file_core::db::Database::open(&task.directory).unwrap();
    let deletions: Vec<_> = db
        .actions_page(0, 100)
        .unwrap()
        .into_iter()
        .filter(|action| matches!(action.kind, jchtools_file_core::model::ActionKind::Delete))
        .collect();
    assert_eq!(deletions.len(), 1, "硬链接不另计删除计划：{deletions:?}");
    assert_eq!(deletions[0].source, "C/report (1).txt");
}

/// 覆盖 C-04：独立的最新文件成为保留者时，也必须保护组内另一物理文件的两个硬链接。
/// 同组其他独立副本仍删除，不能用全部保留掩盖硬链接保护缺陷。
#[test]
fn independent_keeper_does_not_delete_existing_hardlink_pair() {
    let f = Fixture::new();
    let linked = f.write("A/report.txt", b"same-content", 10);
    fs::create_dir_all(f.root.join("B")).unwrap();
    fs::hard_link(&linked, f.root.join("B/report.txt")).unwrap();
    f.write("C/report (1).txt", b"same-content", 30);
    f.write("D/report (2).txt", b"same-content", 20);
    let config = Config {
        dedup_same_name: false,
        dedup_copy_names: true,
        dedup_other_names: false,
        keep_duplicate: KeepPolicy::Newest,
        clean_junk: false,
        clean_copy_name: false,
        ..Config::default()
    };
    let task = prepare_at(&f.root, config, Context::default(), &f.state).unwrap();
    let db = jchtools_file_core::db::Database::open_existing(&task.directory).unwrap();
    let deletions = db.actions_page_filtered(0, 100, Some("delete")).unwrap();
    assert_eq!(
        task.summary.planned_delete, 1,
        "同物理的 A/B 都不是独立待删副本"
    );
    assert_eq!(deletions.len(), 1);
    assert_eq!(deletions[0].source, "D/report (2).txt");
    assert_eq!(deletions[0].keeper.as_ref().unwrap().0, "C/report (1).txt");
    drop(db);
    let applied = apply(&task.directory, Context::default()).unwrap();
    assert_eq!(applied.summary.errors, 0);
    for name in ["A_report.txt", "B_report.txt", "report (1).txt"] {
        assert_eq!(
            fs::read(f.root.join("文档").join(name)).unwrap(),
            b"same-content"
        );
    }
    assert!(!f.root.join("文档/report (2).txt").exists());
    let a = jchtools_file_core::fsutil::snapshot(&f.root.join("文档/A_report.txt")).unwrap();
    let b = jchtools_file_core::fsutil::snapshot(&f.root.join("文档/B_report.txt")).unwrap();
    assert_eq!(
        a.identity, b.identity,
        "归类后两个既有硬链接仍指向同物理文件"
    );
    assert_eq!(fs::read_dir(f.root.join("文档")).unwrap().count(), 3);
}

/// 覆盖 C-04/C-12：另一硬链接不属于启用的名称候选时，扫描标识仍保护候选内的链接。
#[test]
fn hardlink_outside_name_candidates_still_protects_its_peer() {
    let f = Fixture::new();
    let linked = f.write("A/report.txt", b"same-content", 10);
    fs::create_dir_all(f.root.join("B")).unwrap();
    fs::hard_link(&linked, f.root.join("B/alias.bin")).unwrap();
    f.write("C/report.txt", b"same-content", 20);
    let context = Context::default();
    let control = context.control.clone();
    let task = prepare_at(
        &f.root,
        Config {
            dedup_same_name: true,
            dedup_copy_names: false,
            dedup_other_names: false,
            ..Config::default()
        },
        context,
        &f.state,
    )
    .unwrap();
    assert_eq!(task.summary.planned_delete, 0, "扫描识别的两个硬链接都保留");
    assert_eq!(
        control
            .read_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        24,
        "只哈希两份 report.txt，不为硬链接保护额外读取 alias.bin"
    );
    let applied = apply(&task.directory, Context::default()).unwrap();
    assert_eq!(applied.summary.errors, 0);
    assert_eq!(
        fs::read(f.root.join("文档/A_report.txt")).unwrap(),
        b"same-content"
    );
    assert_eq!(
        fs::read(f.root.join("文档/C_report.txt")).unwrap(),
        b"same-content"
    );
    assert_eq!(
        fs::read(f.root.join("其他/alias.bin")).unwrap(),
        b"same-content"
    );
    let a = jchtools_file_core::fsutil::snapshot(&f.root.join("文档/A_report.txt")).unwrap();
    let b = jchtools_file_core::fsutil::snapshot(&f.root.join("其他/alias.bin")).unwrap();
    assert_eq!(a.identity, b.identity);
}

#[test]
fn alias_planned_for_cleanup_still_protects_its_peer_from_deduplication() {
    let f = Fixture::new();
    let linked = f.write("A/report.txt", b"same-content", 10);
    fs::hard_link(&linked, f.root.join("alias.tmp")).unwrap();
    f.write("B/report.txt", b"same-content", 20);
    let task = f.plan(Config {
        clean_temp: true,
        dedup_same_name: true,
        keep_duplicate: KeepPolicy::Newest,
        ..Config::default()
    });
    assert_eq!(task.summary.planned_delete, 1);
    let applied = Fixture::apply(&task);
    assert_eq!(applied.summary.errors, 0);
    assert!(!f.exists("alias.tmp"));
    for name in ["文档/A_report.txt", "文档/B_report.txt"] {
        assert_eq!(fs::read(f.root.join(name)).unwrap(), b"same-content");
    }
}

/// 覆盖 C-02/C-03：不同名开启后，同尺寸候选不再受同名、副本名开关限制。
#[test]
fn other_names_enabled_deduplicates_same_and_copy_names() {
    for names in [
        ["A/report.txt", "B/report.txt"],
        ["A/report.txt", "B/report (1).txt"],
    ] {
        let f = Fixture::new();
        for (index, name) in names.iter().enumerate() {
            f.write(name, b"same-content", 10 + i64::try_from(index).unwrap());
        }
        let config = Config {
            dedup_same_name: false,
            dedup_copy_names: false,
            dedup_other_names: true,
            clean_junk: false,
            clean_copy_name: false,
            ..Config::default()
        };
        let task = prepare_at(&f.root, config, Context::default(), &f.state).unwrap();
        let db = jchtools_file_core::db::Database::open(&task.directory).unwrap();
        let deletions = db.actions_page_filtered(0, 100, Some("delete")).unwrap();
        assert_eq!(
            task.summary.planned_delete, 1,
            "同尺寸同内容必须去重：{names:?}"
        );
        assert_eq!(deletions.len(), 1);
        assert_eq!(deletions[0].source, names[0]);
        assert_eq!(deletions[0].keeper.as_ref().unwrap().0, names[1]);
        drop(db);
        let applied = apply(&task.directory, Context::default()).unwrap();
        assert_eq!(applied.summary.errors, 0);
        assert!(!f.root.join(names[0]).exists(), "只删除较旧副本");
        let kept_name = std::path::Path::new(names[1]).file_name().unwrap();
        assert_eq!(
            fs::read(f.root.join("文档").join(kept_name)).unwrap(),
            b"same-content"
        );
    }
}

/// 覆盖 C-02/S-03：放开名称范围不能把等尺寸、不同内容文件判成副本。
#[test]
fn other_names_enabled_keeps_same_size_different_content() {
    let f = Fixture::new();
    f.write("A/report.txt", b"first", 10);
    f.write("B/report (1).txt", b"other", 11);
    let config = Config {
        dedup_same_name: false,
        dedup_copy_names: false,
        dedup_other_names: true,
        clean_junk: false,
        clean_copy_name: false,
        ..Config::default()
    };
    let task = prepare_at(&f.root, config, Context::default(), &f.state).unwrap();
    assert_eq!(task.summary.planned_delete, 0);
    let applied = apply(&task.directory, Context::default()).unwrap();
    assert_eq!(applied.summary.errors, 0);
    assert_eq!(fs::read(f.root.join("文档/report.txt")).unwrap(), b"first");
    assert_eq!(
        fs::read(f.root.join("文档/report (1).txt")).unwrap(),
        b"other"
    );
}
