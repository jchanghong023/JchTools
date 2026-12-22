#![allow(clippy::unwrap_used)]

use super::*;

const PAYLOAD: [(&str, &[u8]); 4] = [
    ("JchTools.exe", b"foreground"),
    ("JchTools.Background.exe", b"background"),
    ("jchocr.exe", b"command"),
    ("resources/model", b"model"),
];
const MANIFEST: &str = "\u{feff}JchTools.exe\r\nJchTools.Background.exe\r\njchocr.exe\r\nresources\\model\r\n";

struct Fixture {
    home: tempfile::TempDir,
    root: PathBuf,
    stage: PathBuf,
    output: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("程序");
        let stage = root.join("JchTools-update-18001");
        let output = home.path().join("active");
        fs::create_dir_all(stage.join("resources")).unwrap();
        for (relative, data) in PAYLOAD {
            fs::write(stage.join(relative), data).unwrap();
        }
        fs::write(home.path().join("active.files"), MANIFEST).unwrap();
        Self { home, root, stage, output }
    }

    fn deploy(&self, active: &Path, mode: &str) -> u8 {
        deploy([
            self.stage.as_os_str().to_owned(),
            self.root.as_os_str().to_owned(),
            active.as_os_str().to_owned(),
            mode.into(),
            self.output.as_os_str().to_owned(),
        ].into_iter())
    }

    fn assert_activated(&self, path: &Path) {
        let recorded = fs::read_to_string(&self.output).unwrap();
        assert!(Path::new(&recorded).is_absolute());
        assert!(!recorded.starts_with(r"\\?\") && !recorded.ends_with('\n'));
        assert_eq!(fs::canonicalize(recorded).unwrap(), fs::canonicalize(path).unwrap());
        for (relative, data) in PAYLOAD {
            assert_eq!(fs::read(path.join(relative)).unwrap(), data);
        }
    }

    fn assert_rejected_manifest(&self, mode: &str) {
        assert_eq!(self.deploy(&self.root, mode), 0, "{mode}");
        assert_eq!(fs::read(&self.output).unwrap(), b"invalid_manifest", "{mode}");
        for (relative, _) in PAYLOAD {
            assert!(
                !self.root.join(relative).exists(),
                "{mode}: 无效清单的载荷 {relative} 不得发布"
            );
        }
    }
}

#[test]
fn clean_reinstall_and_unavailable_process_check_both_publish_the_whole_payload() {
    for mode in ["fresh", "isolate"] {
        let fixture = Fixture::new();
        assert_eq!(fixture.deploy(&fixture.root, mode), 0);
        if mode == "fresh" {
            fixture.assert_activated(&fixture.root);
            assert!(!fixture.stage.exists());
        } else {
            fixture.assert_activated(&fixture.stage);
            assert!(!fixture.root.join("JchTools.exe").exists());
        }
    }
}

#[test]
fn replace_same_and_modified_payload_in_registered_numbered_directory_only() {
    let fixture = Fixture::new();
    let active = fixture.root.join("秒启工具箱-update-223");
    fs::create_dir_all(active.join("resources")).unwrap();
    fs::write(active.join("JchTools.exe"), b"foreground").unwrap();
    let old = active.join("JchTools.Background.exe");
    fs::write(&old, b"newer but modified").unwrap();
    let retained = fixture.home.path().join("retained");
    fs::hard_link(&old, &retained).unwrap();
    let mut permissions = fs::metadata(&old).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&old, permissions).unwrap();
    fs::write(active.join("resources/model"), b"old").unwrap();
    fs::write(active.join("resources/data"), b"user data").unwrap();
    fs::write(fixture.root.join("JchTools.exe"), b"unregistered").unwrap();

    assert_eq!(fixture.deploy(&active, "replace"), 0);
    fixture.assert_activated(&active);
    assert_eq!(fs::read(active.join("resources/data")).unwrap(), b"user data");
    assert_eq!(fs::read(fixture.root.join("JchTools.exe")).unwrap(), b"unregistered");
    assert_eq!(fs::read(&retained).unwrap(), b"newer but modified");
    assert!(fs::metadata(&retained).unwrap().permissions().readonly());
    native::remove_file(&retained).unwrap();
}

#[test]
fn locked_later_file_restores_changes_and_activates_the_intact_stage() {
    let fixture = Fixture::new();
    let first = fixture.root.join("JchTools.Background.exe");
    fs::write(&first, b"old background").unwrap();
    let last = fixture.root.join("jchocr.exe");
    fs::write(&last, b"old command").unwrap();
    let lock = OpenOptions::new().read(true).share_mode(1).open(&last).unwrap();

    assert_eq!(fixture.deploy(&fixture.root, "replace"), 0);
    fixture.assert_activated(&fixture.stage);
    assert_eq!(fs::read(first).unwrap(), b"old background");
    assert_eq!(fs::read(last).unwrap(), b"old command");
    assert!(!fixture.root.join("JchTools.exe").exists());
    assert!(!fixture.root.join("resources").exists());
    assert!(!fixture.root.join("JchTools-deployment-18001").exists());
    drop(lock);
}

#[test]
fn blocked_rollback_retains_backup_and_subsequent_install_avoids_mixed_tree() {
    let fixture = Fixture::new();
    let old = fixture.root.join("JchTools.Background.exe");
    fs::write(&old, b"old background").unwrap();
    let pending = fixture.root.join("JchTools-deployment-18000");
    let plan = prepare(&fixture.stage, &fs::canonicalize(&fixture.root).unwrap(), &fixture.output).unwrap();
    let mut swap = Swap::begin(pending.clone()).unwrap();
    swap.apply(&plan, &fixture.root, Mode::Replace).unwrap();
    let lock = OpenOptions::new().read(true).share_mode(1).open(&old).unwrap();
    swap.finish(false);
    drop(lock);
    drop(plan);

    assert_eq!(fixture.deploy(&fixture.root, "replace"), 0);
    fixture.assert_activated(&fixture.stage);
    assert_eq!(fs::read(pending.join("0")).unwrap(), b"old background");
    assert!(pending.join(PENDING).is_file());
}

#[test]
fn fresh_never_replaces_foreign_files_and_result_must_not_already_exist() {
    let fixture = Fixture::new();
    let foreign = fixture.root.join("jchocr.exe");
    fs::write(&foreign, b"foreign command").unwrap();
    fs::write(&fixture.output, b"already exists").unwrap();
    assert_eq!(fixture.deploy(&fixture.root, "fresh"), 0);
    assert_eq!(fs::read(&fixture.output).unwrap(), b"already exists");
    fs::remove_file(&fixture.output).unwrap();

    assert_eq!(fixture.deploy(&fixture.root, "fresh"), 0);
    fixture.assert_activated(&fixture.stage);
    assert_eq!(fs::read(foreign).unwrap(), b"foreign command");
    assert!(!fixture.root.join("JchTools.exe").exists());
}

#[test]
fn target_junction_is_isolated_and_stage_junction_is_not_published() {
    let fixture = Fixture::new();
    let outside = fixture.home.path().join("outside");
    let link = fixture.root.join("resources");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("model"), b"unrelated model").unwrap();
    let junction = |path: &Path| {
        let status = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(path)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    };
    junction(&link);
    assert_eq!(fixture.deploy(&fixture.root, "replace"), 0);
    fixture.assert_activated(&fixture.stage);
    assert_eq!(fs::read(outside.join("model")).unwrap(), b"unrelated model");

    fs::remove_file(&fixture.output).unwrap();
    fs::remove_dir_all(fixture.stage.join("resources")).unwrap();
    junction(&fixture.stage.join("resources"));
    assert_eq!(fixture.deploy(&fixture.root, "isolate"), 0);
    assert_eq!(fs::read(&fixture.output).unwrap(), b"invalid_manifest");
}

#[test]
fn extra_missing_duplicate_or_escaping_manifest_members_never_publish() {
    for mode in ["replace", "isolate"] {
        let fixture = Fixture::new();
        let injected = fixture.stage.join("injected.exe");
        fs::write(&injected, b"unknown executable").unwrap();
        fixture.assert_rejected_manifest(mode);
        assert!(!fixture.root.join("injected.exe").exists());
        fs::remove_file(&fixture.output).unwrap();
        fs::remove_file(injected).unwrap();

        let manifest = fixture.home.path().join("active.files");
        for extra in ["JchTools.exe", "missing.exe", "../outside", "x:stream", "x//a"] {
            fs::write(&manifest, format!("{MANIFEST}{extra}\n")).unwrap();
            fixture.assert_rejected_manifest(mode);
            fs::remove_file(&fixture.output).unwrap();
        }

        fs::write(&manifest, MANIFEST).unwrap();
        fs::remove_file(fixture.stage.join("jchocr.exe")).unwrap();
        fixture.assert_rejected_manifest(mode);
    }
}

#[test]
fn storage_errors_do_not_confuse_access_or_check_failures_with_disk_full() {
    assert!(disk_full(&io::ErrorKind::StorageFull.into()));
    for win32 in [39, 112] {
        assert!(disk_full(&io::Error::from_raw_os_error(win32)));
    }
    for win32 in [2, 5, 32, 87] {
        assert!(!disk_full(&io::Error::from_raw_os_error(win32)));
    }
}
