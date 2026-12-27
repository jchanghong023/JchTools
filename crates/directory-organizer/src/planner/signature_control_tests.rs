use super::dedup::count_logical_bytes;
use jchtools_file_core::{
    config::Config,
    control::{Context, Control},
    model::Snapshot,
    rules::detect_extension,
    scan::scan,
    task::create_task_db,
};
use std::collections::HashSet;

/// 1×1 透明 PNG（夹具字节内联，不依赖仓库外部文件）。
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[test]
fn signature_detection_cancellation_is_not_swallowed() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("valid.txt");
    std::fs::write(&source, PNG_1X1).unwrap();
    let control = Control::default();
    control.cancel();
    assert!(
        detect_extension(&source, &control).is_err(),
        "真实 detector 返回的用户取消必须传播，不能按未知类型继续并标记 ready"
    );
}

#[test]
fn signature_detection_valid_png_reports_extension_without_touching_file() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("valid.txt");
    std::fs::write(&source, PNG_1X1).unwrap();
    let control = Control::default();
    assert_eq!(detect_extension(&source, &control).unwrap(), Some("png"));
    assert_eq!(std::fs::read(&source).unwrap(), PNG_1X1);
    assert!(!control.is_cancelled());
}

#[test]
fn valid_signature_changes_both_category_and_extension_in_plan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let (_guard, mut job) = create_task_db(
        &temp.path().join("state"),
        &root,
        Config {
            fix_extension: true,
            dedup_same_name: false,
            dedup_copy_names: false,
            dedup_other_names: false,
            ..Config::default()
        },
        Context::default(),
        "analyzing",
    )
    .unwrap();
    for (name, payload) in [
        ("picture.txt", PNG_1X1),
        ("right.png", PNG_1X1),
        ("truncated.txt", &PNG_1X1[..12]),
    ] {
        std::fs::write(root.join(name), payload).unwrap();
    }

    scan(&mut job, false, &temp.path().join("state"), None).unwrap();
    super::build(&mut job).unwrap();
    let actions = job.db.actions_page_filtered(0, 10, Some("move")).unwrap();
    let destination = |name: &str| {
        actions.iter().find(|row| row.source == name).unwrap().target.as_deref()
    };
    assert_eq!(destination("picture.txt"), Some("图片/picture.png"));
    assert_eq!(destination("right.png"), Some("图片/right.png"));
    assert_eq!(destination("truncated.txt"), Some("文档/truncated.txt"));
    assert_eq!(std::fs::read(root.join("picture.txt")).unwrap(), PNG_1X1);
    let notice: String = job.db.conn.query_row(
        "SELECT source FROM events WHERE phase='类型检测'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(notice, "picture.txt");
}

#[test]
fn signature_detection_unreliable_content_keeps_existing_extension() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("unreliable.txt");
    let bytes = b"\x89PNG\r\n\x1a\n\0\0\0\0";
    std::fs::write(&source, bytes).unwrap();
    let control = Control::default();
    assert_eq!(detect_extension(&source, &control).unwrap(), None);
    assert_eq!(std::fs::read(&source).unwrap(), bytes);
    assert_eq!(source.extension().unwrap(), "txt");
    assert!(!control.is_cancelled());
}

#[test]
fn unavailable_signature_keeps_original_classification_and_records_reason() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let state = temp.path().join("state");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.txt"), PNG_1X1).unwrap();
    let (_guard, mut job) = create_task_db(
        &state,
        &root,
        Config {
            fix_extension: true,
            dedup_same_name: false,
            dedup_copy_names: false,
            ..Config::default()
        },
        Context::default(),
        "analyzing",
    ).unwrap();
    scan(&mut job, false, &state, None).unwrap();
    std::fs::remove_file(root.join("file.txt")).unwrap();
    super::build(&mut job).unwrap();

    let plan = job.db.actions_page_filtered(0, 10, Some("move")).unwrap();
    assert_eq!(plan[0].target.as_deref(), Some("文档/file.txt"));
    let reason: String = job.db.conn.query_row(
        "SELECT reason FROM events WHERE phase='类型检测' AND source='file.txt' AND result='跳过'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(reason.contains("保留原扩展名"));
}

fn snapshot(identity: &str) -> Snapshot {
    Snapshot {
        size: 19,
        modified_ns: Some(0),
        created_ns: None,
        identity: identity.into(),
        links: 2,
    }
}

#[test]
fn review_f19_logical_size_uses_only_reliable_identity() {
    let mut identities = HashSet::new();
    let reliable = if cfg!(windows) { "1:0:42" } else { "1:42" };
    let mut snapshot = snapshot(reliable);
    assert_eq!(count_logical_bytes(Some(&snapshot), &mut identities), 19);
    assert_eq!(count_logical_bytes(Some(&snapshot), &mut identities), 0);
    #[cfg(windows)]
    let degenerate = ["1:0:0", "1:2:3:4", "1:x:42"];
    #[cfg(not(windows))]
    let degenerate = ["1:0", "x:42", "1:2:3"];
    for identity in ["", "unknown", "0:0:0", "invalid:1:2", "0:0"]
        .into_iter()
        .chain(degenerate)
    {
        snapshot.identity = identity.into();
        assert_eq!(count_logical_bytes(Some(&snapshot), &mut identities), 19, "{identity}");
        assert_eq!(count_logical_bytes(Some(&snapshot), &mut identities), 19, "{identity}");
    }
    assert_eq!(count_logical_bytes(None, &mut identities), 0);
}
