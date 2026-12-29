use super::*;
use crate::config::{next_revision, tests::item};
use tempfile::tempdir;

#[test]
fn empty_storage_and_successive_saves_survive_reload() {
    let root = tempdir().unwrap();
    let directory = root.path().join("new-state");
    let empty = load_at(&directory).unwrap();
    assert_eq!(empty, Config::default());
    assert!(!directory.exists());
    let draft = Config {
        port: 16542,
        items: vec![item("/B"), item("/a")],
        ..empty
    };
    let mut committed = draft.clone();
    committed.revision = next_revision(0, draft.revision).unwrap();
    persist_at(&directory, &committed).unwrap();
    let recovered = load_at(&directory).unwrap();
    assert!(draft.is_committed(&recovered));
    assert_eq!(recovered, committed);
    assert!(next_revision(recovered.revision, draft.revision).is_err());

    committed.revision = 2;
    committed.items.clear();
    persist_at(&directory, &committed).unwrap();
    assert_eq!(load_at(&directory).unwrap(), committed);
}

#[test]
fn restart_keeps_a_mapping_when_its_target_disappears_or_becomes_a_directory() {
    let root = tempdir().unwrap();
    let file = root.path().join("pending-report.pdf");
    let mut report = item("/report");
    report.file = file.to_str().unwrap().into();
    let saved = Config { revision: 3, items: vec![report], ..Config::default() };
    assert!(saved.validate().is_ok(), "未生成的文件可以发布");
    persist_at(root.path(), &saved).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(saved.validate().unwrap_err().contains("第 1 项"));
    assert_eq!(load_at(root.path()).unwrap(), saved, "运行时目标类型变化不会使其他路由在重启时一并丢失");
}

#[test]
fn configurations_with_bad_schema_or_conflicting_routes_are_not_loaded() {
    let root = tempdir().unwrap();
    let path = root.path().join(FILE_NAME);
    for (document, reason) in [
        (r#"{"version":1,"config":{"revision":1,"port":47863,"items":[]}"#, "配置损坏"),
        (r#"{"version":1,"config":{"revision":1,"port":65536,"items":[]}}"#, "配置损坏"),
        (r#"{"version":1,"config":{"port":47863,"items":[]}}"#, "配置损坏"),
        (r#"{"version":2,"config":{"revision":1,"port":47863,"items":[]}}"#, "配置版本 2"),
    ] {
        fs::write(&path, document).unwrap();
        let error = load_at(root.path()).unwrap_err();
        assert!(error.contains(reason));
        assert!(error.contains(&*path.to_string_lossy()));
        assert!(error.contains("托盘退出") && error.contains("改名备份"));
        assert_eq!(fs::read_to_string(&path).unwrap(), document);
    }
    let mut bad = Config { revision: 1, items: vec![item("/good"), item("/good/updated-at")], ..Config::default() };
    persist_at(root.path(), &bad).unwrap();
    assert!(load_at(root.path()).unwrap_err().contains("冲突"));
    bad.items[1].path = "/other".into();
    bad.items[1].file = r"relative\not-a-file".into();
    persist_at(root.path(), &bad).unwrap();
    assert!(load_at(root.path()).unwrap_err().contains("第 2 项"));
}

#[test]
fn failed_write_does_not_replace_any_saved_value_or_leave_the_partial_copy() {
    let root = tempdir().unwrap();
    let baseline = Config { revision: 8, items: vec![item("/a")], ..Config::default() };
    persist_at(root.path(), &baseline).unwrap();
    let path = root.path().join(FILE_NAME);
    let failed = atomic_replace(&path, |writer| {
        writer.write_all(b"{\"version\":1,")?;
        Err(io::Error::other("模拟空间不足"))
    });
    assert_eq!(failed.unwrap_err().to_string(), "模拟空间不足");
    assert_eq!(load_at(root.path()).unwrap(), baseline);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);

    let blocked = root.path().join("no-directory");
    fs::write(&blocked, "原文件").unwrap();
    assert!(persist_at(&blocked, &baseline).unwrap_err().contains("无法保存"));
    assert_eq!(fs::read_to_string(&blocked).unwrap(), "原文件");
}

#[test]
fn stage_ids_are_independent_one_time_state_directory_records() {
    let root = tempdir().unwrap();
    let first = Config { items: vec![item("/a")], ..Config::default() };
    let second = Config { port: 47864, ..first.clone() };
    let id1 = stage_at(root.path(), &first).unwrap();
    let id2 = stage_at(root.path(), &second).unwrap();
    assert_ne!(id1, id2);
    for invalid in ["..", "../file-server.json", "abcdef01234567/9", "abcdef0123-56789"] {
        assert!(staged_at(root.path(), invalid).unwrap_err().contains("标识无效"));
    }
    assert_eq!(staged_at(root.path(), &id2).unwrap(), second);
    assert_eq!(staged_at(root.path(), &id1).unwrap(), first);
    assert!(staged_at(root.path(), &id1).unwrap_err().contains("无法读取暂存"));
    assert_eq!(load_at(root.path()).unwrap(), Config::default());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn an_unsent_stage_can_be_discarded_without_affecting_other_records() {
    let root = tempdir().unwrap();
    let saved = Config { revision: 2, ..Config::default() };
    persist_at(root.path(), &saved).unwrap();
    let discarded = stage_at(root.path(), &saved).unwrap();
    let other = stage_at(root.path(), &saved).unwrap();
    assert!(discard_stage_at(root.path(), "../file-server.json").is_err());
    discard_stage_at(root.path(), &discarded).unwrap();
    assert!(staged_at(root.path(), &discarded).is_err());
    assert_eq!(staged_at(root.path(), &other).unwrap(), saved);
    assert_eq!(load_at(root.path()).unwrap(), saved);
}

#[test]
fn malformed_stage_is_consumed_without_touching_saved_configuration() {
    let root = tempdir().unwrap();
    let saved = Config { revision: 2, ..Config::default() };
    persist_at(root.path(), &saved).unwrap();
    let id = stage_at(root.path(), &saved).unwrap();
    let stage_path = root.path().join(format!("{STAGE_PREFIX}{id}{STAGE_SUFFIX}"));
    fs::write(&stage_path, "不完整的暂存").unwrap();
    assert!(staged_at(root.path(), &id).unwrap_err().contains("配置损坏"));
    assert!(!stage_path.exists());
    discard_stage_at(root.path(), &id).unwrap();
    assert_eq!(load_at(root.path()).unwrap(), saved);
}

#[test]
fn lock_preparation_does_not_create_or_replace_a_config() {
    let root = tempdir().unwrap();
    let path = root.path().join("state");
    assert_eq!(lock_path_at(&path).unwrap(), path.join("file-server.lock"));
    assert_eq!(load_at(&path).unwrap(), Config::default());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    fs::write(path.join(FILE_NAME), "资料").unwrap();
    assert_eq!(lock_path_at(&path).unwrap(), path.join("file-server.lock"));
    assert_eq!(fs::read_to_string(path.join(FILE_NAME)).unwrap(), "资料");
}
