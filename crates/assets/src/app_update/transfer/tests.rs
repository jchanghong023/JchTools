#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::io::Cursor;

use super::*;
use serde_json::{json, Value};

const PAYLOAD: &[u8] = b"synthetic installer";
const NEXT: &str = "200.0.0";

fn index(version: &str, payload: &[u8]) -> Value {
    json!({
        "schema": 1,
        "channel": "release",
        "platform": "windows-x64",
        "version": version,
        "artifact": format!("installer/{version}/installer-{version}.exe"),
        "size": payload.len(),
        "sha256": hex::encode(Sha256::digest(payload)),
    })
}

#[test]
fn release_selection_compares_all_numeric_segments_and_rejects_other_channels() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    for (remote, installed, update) in [
        ("1.10.0", "1.9.9", Some("1.10.0")),
        ("1.10.0", "1.10.0", None),
        ("1.9.9", "1.10.0", None),
        ("1.10.1", "1.10.0", Some("1.10.1")),
    ] {
        let selected = check_with(
            dir.path(),
            &cancel,
            |_, _| {},
            installed,
            |coordinate, _| {
                if coordinate == INDEX {
                    return Ok(Cursor::new(index(remote, PAYLOAD).to_string().into_bytes()));
                }
                assert_eq!(Some(remote), update, "同版或旧版不得请求安装包");
                assert_eq!(
                    coordinate,
                    format!("installer/{remote}/installer-{remote}.exe")
                );
                Ok(Cursor::new(PAYLOAD.to_vec()))
            },
        )
        .unwrap();
        assert_eq!(selected.as_deref(), update);
    }

    for (field, invalid) in [
        ("schema", json!(2)),
        ("channel", json!("debug")),
        ("platform", json!("windows-arm64")),
        ("version", json!("1.10.0-SNAPSHOT")),
        ("version", json!("1.10.0-rc.1")),
        ("version", json!("1.10")),
        ("version", json!("01.10.0")),
        (
            "artifact",
            json!("../installer/1.10.0/installer-1.10.0.exe"),
        ),
        ("artifact", json!("installer%2f1.10.0/installer-1.10.0.exe")),
        ("artifact", json!("https://github.com/installer.exe")),
        ("artifact", json!("installer/1.9.9/installer-1.9.9.exe")),
        ("size", json!(0)),
        ("sha256", json!("A".repeat(64))),
    ] {
        let mut candidate = index("1.10.0", PAYLOAD);
        candidate[field] = invalid;
        let result = check_with(
            dir.path(),
            &cancel,
            |_, _| {},
            "1.9.0",
            |coordinate, _| {
                assert_eq!(coordinate, INDEX, "无效清单不得请求安装包：{candidate}");
                Ok(Cursor::new(candidate.to_string().into_bytes()))
            },
        );
        assert!(result.is_err(), "{candidate}");
    }
}

#[test]
fn valid_package_is_recovered_and_reused_but_equal_length_tampering_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let package_requests = Cell::new(0);
    let fetch = |coordinate: &str, _| {
        if coordinate == INDEX {
            Ok(Cursor::new(index(NEXT, PAYLOAD).to_string().into_bytes()))
        } else {
            package_requests.set(package_requests.get() + 1);
            Ok(Cursor::new(PAYLOAD.to_vec()))
        }
    };
    let check = || check_with(dir.path(), &cancel, |_, _| {}, APP_VERSION, fetch);
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(ready(dir.path()).unwrap().as_deref(), Some(NEXT));
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(package_requests.get(), 1);
    assert!(verified(dir.path(), "199.0.0").is_err());
    let (path, file) = verified(dir.path(), NEXT).unwrap();
    drop(file);

    fs::write(path, vec![0; PAYLOAD.len()]).unwrap();
    assert!(ready(dir.path()).unwrap_err().contains("SHA-256"));
    assert!(verified(dir.path(), NEXT).unwrap_err().contains("SHA-256"));
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(package_requests.get(), 2);
}

#[test]
fn invalid_or_cancelled_download_leaves_previous_update_ready_and_no_partial() {
    let dir = tempfile::tempdir().unwrap();
    cache_fixture(dir.path(), NEXT, PAYLOAD);
    let cancel = AtomicBool::new(false);
    let expected = b"new package";
    for (body, reason, stop) in [
        (&b"short"[..], "未完整", false),
        (&b"new package plus"[..], "超过", false),
        (&b"not package"[..], "SHA-256", false),
        (&expected[..], "停止", true),
    ] {
        cancel.store(false, Ordering::Relaxed);
        let result = check_with(
            dir.path(),
            &cancel,
            |written, _| {
                if stop && written > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            APP_VERSION,
            |coordinate, _| {
                Ok(Cursor::new(if coordinate == INDEX {
                    index("201.0.0", expected).to_string().into_bytes()
                } else {
                    body.to_vec()
                }))
            },
        );
        assert!(result.unwrap_err().contains(reason));
        assert!(!dir.path().join("installer.part").exists());
        assert_eq!(ready(dir.path()).unwrap().as_deref(), Some(NEXT));
    }
}

#[test]
fn disk_full_during_stream_never_publishes_partial_installer() {
    struct FullDisk<'a>(&'a mut File, bool);
    impl Write for FullDisk<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.1 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.1 = true;
            self.0.write(&bytes[..1])
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let bytes = index(NEXT, PAYLOAD).to_string();
    let (manifest, _) = Manifest::read(bytes.as_bytes()).unwrap();
    let temporary = dir.path().join("installer.part");
    let package = manifest.package(dir.path());
    assert!(publish(temporary.clone(), &package, |file| {
        copy_verified(PAYLOAD, FullDisk(file, false), &manifest, |_| Ok(()))
    })
    .unwrap_err()
    .contains("无法保存更新缓存"));
    assert!(!package.exists());
    assert!(!temporary.exists());
    assert_eq!(ready(dir.path()).unwrap(), None);
}

#[cfg(windows)]
#[test]
fn locked_installer_cannot_be_changed_or_replaced_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let path = cache_fixture(dir.path(), NEXT, PAYLOAD);
    let (_, guard) = verified(dir.path(), NEXT).unwrap();
    assert!(File::open(&path).is_ok(), "启动器必须仍可读取安装包");
    assert!(OpenOptions::new().write(true).open(&path).is_err());
    assert!(fs::rename(&path, dir.path().join("moved.exe")).is_err());
    assert!(fs::remove_file(&path).is_err());
    drop(guard);
    fs::hard_link(&path, dir.path().join("alias.exe")).unwrap();
    assert!(verified(dir.path(), NEXT).unwrap_err().contains("硬链接"));
}
