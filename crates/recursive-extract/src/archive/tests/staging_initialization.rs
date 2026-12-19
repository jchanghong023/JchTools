use super::Staging;
use jchtools_file_core::control::Context;
use std::fs;

#[test]
fn failed_initialization_removes_only_the_owned_workspace() {
    let root = tempfile::tempdir().unwrap();
    let container = root.path().join(".jchtools-work");
    fs::create_dir(&container).unwrap();
    let existing = container.join("keep.txt");
    fs::write(&existing, b"user").unwrap();
    for (name, diagnostic) in [
        ("OWNER", "无法初始化解压所有权标记"),
        ("content", "无法初始化解压内容目录"),
    ] {
        let stage = Staging::allocate(root.path(), &Context::default()).unwrap();
        let directory = stage.directory.clone();
        fs::create_dir(directory.join(name)).unwrap();
        let error = stage.initialize().err().unwrap();
        assert!(error.to_string().contains(diagnostic), "{error:#}");
        assert!(!directory.exists());
        assert_eq!(fs::read(&existing).unwrap(), b"user");
    }
}

#[test]
fn occupied_workspace_id_uses_new_container_without_touching_old_workspace() {
    let root = tempfile::tempdir().unwrap();
    let existing = root.path().join(".jchtools-work/occupied");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("OWNER"), b"existing owner").unwrap();
    let (directory, created) =
        Staging::create_directory(root.path(), "occupied", &Context::default()).unwrap();
    assert_eq!(directory, root.path().join(".jchtools-work (1)/occupied"));
    assert!(created && directory.is_dir());
    assert_eq!(fs::read(existing.join("OWNER")).unwrap(), b"existing owner");
}

#[test]
fn owned_container_is_not_removed_if_it_now_contains_user_files() {
    let root = tempfile::tempdir().unwrap();
    let (events, receiver) = jchtools_file_core::control::event_channel();
    let context = Context {
        events: Some(events),
        ..Context::default()
    };
    let stage = Staging::new(root.path(), &context).unwrap();
    let directory = stage.directory.clone();
    let keep = directory.parent().unwrap().join("keep.txt");
    fs::write(&keep, b"user").unwrap();
    drop(stage);
    assert!(!directory.exists());
    assert_eq!(fs::read(keep).unwrap(), b"user");
    assert!(receiver.try_recv().is_err(), "保留用户文件不是清理故障");
}
