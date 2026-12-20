use super::{
    clipboard_calls, clipboard_last_text, script_clipboard, write_clipboard, ClipboardScript,
    Delivery, Item, Settings, LIMIT,
};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

// CC-03：新版本或暂停取代旧任务，已取消的写入不得接触真实剪贴板。
#[test]
fn superseded_delivery_cannot_write() {
    script_clipboard(vec![]);
    let cancel = Arc::new(AtomicBool::new(false));
    let old = Delivery {
        oid: "old".into(),
        cancel: cancel.clone(),
    };
    drop(old);
    assert!(cancel.load(Ordering::Acquire));
    assert_eq!(
        write_clipboard("旧内容", &cancel, &Mutex::new(false))
            .err()
            .unwrap(),
        "已取消接收"
    );
    assert_eq!(clipboard_calls(), 0);
}

#[test]
fn settings_key_distinguishes_repositories_and_loads_missing_as_default() {
    let a = Settings {
        repository: "https://example.invalid/a.git".into(),
        ..Settings::default()
    };
    let b = Settings {
        repository: "https://example.invalid/b.git".into(),
        ..Settings::default()
    };
    assert_eq!(a.key(), a.key());
    assert_ne!(a.key(), b.key());
    assert_eq!(a.key().len(), 64);
    assert!(a.key().bytes().all(|byte| byte.is_ascii_hexdigit()));

    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nested").join("cross.json");
    assert_eq!(Settings::load(&missing).unwrap().repository, "");
}

#[test]
fn relocated_settings_keep_deduplication_and_unconfirmed_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("cross-clipboard.json");
    let fixture = Settings {
        repository: "https://example.invalid/team.git".into(),
        received: [("repo".into(), "acknowledged".into())].into(),
        pending: [("repo".into(), "possibly-written".into())].into(),
        ..Settings::default()
    };
    fixture.save(&old).unwrap();
    let path = super::settings_path(dir.path()).unwrap();
    let mut state = Settings::load(&path).unwrap();
    assert_eq!(state.received, fixture.received);
    assert_eq!(state.pending, fixture.pending);
    state.paused = true;
    state.save_configuration(&path).unwrap();
    let latest = Settings::load(&super::settings_path(dir.path()).unwrap()).unwrap();
    assert!(latest.paused);
    assert_eq!(latest.received, fixture.received);
    assert_eq!(latest.pending, fixture.pending);
    assert!(!Settings::load(&old).unwrap().paused);
}

#[test]
fn settings_save_load_round_trips_and_merges_received_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("cross.json");
    let mut received = BTreeMap::new();
    received.insert("repo-key".to_string(), "oid-1".to_string());
    let settings = Settings {
        repository: "https://example.invalid/repo.git".into(),
        paused: true,
        received,
        ..Settings::default()
    };
    settings.save(&path).unwrap();
    // 临时文件已原子落盘，目录里只应留下目标与后续锁文件之外的持久文件。
    assert_eq!(
        Settings::load(&path).unwrap().repository,
        settings.repository
    );
    assert!(Settings::load(&path).unwrap().paused);

    // 磁盘上的接收进度保留，显式保存只更新仓库与暂停状态。
    let mut disk = Settings::load(&path).unwrap();
    disk.received
        .insert("other-key".to_string(), "oid-2".to_string());
    disk.pending.insert("repo-key".into(), "pending-oid".into());
    disk.save(&path).unwrap();
    let edit = Settings {
        repository: "https://example.invalid/other.git".into(),
        ..Settings::default()
    };
    edit.save_configuration(&path).unwrap();
    let merged = Settings::load(&path).unwrap();
    assert_eq!(merged.repository, "https://example.invalid/other.git");
    assert!(!merged.paused);
    assert_eq!(
        merged.received.get("repo-key").map(String::as_str),
        Some("oid-1")
    );
    assert_eq!(
        merged.received.get("other-key").map(String::as_str),
        Some("oid-2")
    );
    assert_eq!(
        merged.pending.get("repo-key").map(String::as_str),
        Some("pending-oid")
    );
    assert!(path.with_extension("lock").exists());
}

#[test]
fn settings_repairs_unparseable_disk_config_on_explicit_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    fs::write(&path, b"not json").unwrap();
    assert!(Settings::load(&path)
        .err()
        .unwrap()
        .contains("剪贴板配置无效"));
    let settings = Settings {
        repository: "https://example.invalid/fixed.git".into(),
        ..Settings::default()
    };
    settings.save_configuration(&path).unwrap();
    assert_eq!(
        Settings::load(&path).unwrap().repository,
        "https://example.invalid/fixed.git"
    );
}

#[test]
fn settings_save_into_file_parent_fails_instead_of_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, b"x").unwrap();
    let path = blocker.join("cross.json");
    assert!(Settings::default().save(&path).is_err());
    assert!(Settings::default().save_configuration(&path).is_err());
}

#[test]
fn valid_name_rejects_reserved_trailing_and_control_names() {
    for valid in [
        "a.txt",
        "123",
        ".hidden",
        "a b.txt",
        "COM10",
        "CONSOLE",
        "comx",
        "lpt",
        "数据-文件.bin",
        "notes[1].md",
    ] {
        assert!(Item::valid_name(valid), "{valid} should be valid");
    }
    for invalid in [
        "",
        "a.",
        "a ",
        "x.txt.",
        "CON",
        "con.txt",
        "CON ",
        "PRN",
        "AUX",
        "NUL",
        "CONIN$",
        "CONOUT$",
        "conin$.txt",
        "COM0",
        "COM1",
        "com9",
        "LPT0",
        "COM¹",
        "COM²",
        "COM³",
        "a/b",
        "a\\b",
        "a:b",
        "a*b",
        "a?b",
        "a\"b",
        "a<b",
        "a>b",
        "a|b",
        "a\nb",
        "a\tb",
        "../escape.txt",
    ] {
        assert!(!Item::valid_name(invalid), "{invalid:?} should be invalid");
    }
    assert!(Item::valid_name(&"a".repeat(1024)));
    assert!(!Item::valid_name(&"a".repeat(1025)));
    // 长度按字节计：512 个三字节字符正好 1536 字节，超过上限。
    assert!(!Item::valid_name(&"字".repeat(512)));
}

#[test]
fn item_len_and_empty_cover_all_variants() {
    assert_eq!(Item::Text("你好".into()).len(), 6);
    assert_eq!(Item::Image(vec![1, 2, 3]).len(), 3);
    assert_eq!(Item::File("a.bin".into(), vec![9]).len(), 1);
    assert!(Item::Text(String::new()).is_empty());
    assert!(Item::Image(Vec::new()).is_empty());
    assert!(Item::File("a.bin".into(), Vec::new()).is_empty());
    assert!(!Item::Text("x".into()).is_empty());
}

#[test]
fn file_selection_rejects_unsafe_names_before_touching_path() {
    let dir = tempfile::tempdir().unwrap();
    let reserved = dir.path().join("LPT1.txt");
    assert_eq!(
        Item::file(&reserved, LIMIT).unwrap_err(),
        "LPT1.txt：文件名无效"
    );
}

#[test]
fn settings_distinguishes_unreadable_paths_from_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Settings::load(dir.path())
        .err()
        .unwrap()
        .starts_with("无法读取剪贴板配置："));
}

#[test]
fn item_file_reads_plain_file_within_remaining_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    fs::write(&path, b"hello\x00world").unwrap();
    assert_eq!(
        Item::file(&path, 11).unwrap(),
        Item::File("notes.txt".into(), b"hello\x00world".to_vec())
    );
    assert_eq!(
        Item::file(&path, 10).err().unwrap(),
        "notes.txt：原件合计超过 1 MB，请缩减后再添加"
    );
    assert_eq!(
        Item::file(&path, 0).err().unwrap(),
        "notes.txt：原件合计超过 1 MB，请缩减后再添加"
    );
}

#[test]
fn item_file_rejects_missing_directory_and_nameless_paths() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        Item::file(&dir.path().join("gone.txt"), LIMIT)
            .err()
            .unwrap(),
        "gone.txt：无法读取文件"
    );
    assert!(Item::file(&dir.path().join("sub"), 16)
        .err()
        .unwrap()
        .contains("无法读取文件"));
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    assert_eq!(Item::file(&sub, 16).err().unwrap(), "sub：请选普通文件");
    assert_eq!(Item::file(Path::new(".."), 16).err().unwrap(), "文件名无效");
    assert_eq!(Item::file(Path::new(""), 16).err().unwrap(), "文件名无效");
}

#[test]
fn write_clipboard_rejects_empty_and_nul_before_touching_clipboard() {
    for text in ["", "a\0b"] {
        script_clipboard(vec![ClipboardScript::Written]);
        assert_eq!(
            write_clipboard(text, &AtomicBool::new(false), &Mutex::new(false))
                .err()
                .unwrap(),
            "没有可写入的文字或包含空字符，原剪贴板未改动"
        );
        assert_eq!(clipboard_calls(), 0);
    }
}

#[test]
fn write_clipboard_honours_cancel_and_closed_before_any_attempt() {
    script_clipboard(vec![ClipboardScript::Written]);
    assert_eq!(
        write_clipboard("正文", &AtomicBool::new(true), &Mutex::new(false))
            .err()
            .unwrap(),
        "已取消接收"
    );
    assert_eq!(clipboard_calls(), 0);

    script_clipboard(vec![ClipboardScript::Written]);
    assert_eq!(
        write_clipboard("正文", &AtomicBool::new(false), &Mutex::new(true))
            .err()
            .unwrap(),
        "已取消接收"
    );
    assert_eq!(clipboard_calls(), 0);
}

#[test]
fn write_clipboard_writes_text_on_first_success() {
    script_clipboard(vec![ClipboardScript::Written]);
    write_clipboard("第一份\n正文", &AtomicBool::new(false), &Mutex::new(false)).unwrap();
    assert_eq!(clipboard_calls(), 1);
    assert_eq!(clipboard_last_text(), "第一份\n正文");
}

#[test]
fn write_clipboard_retries_transient_open_and_write_errors() {
    script_clipboard(vec![
        ClipboardScript::OpenFailed(arboard::Error::ClipboardOccupied),
        ClipboardScript::WriteFailed(arboard::Error::ConversionFailure, false),
        ClipboardScript::Written,
    ]);
    write_clipboard("重试正文", &AtomicBool::new(false), &Mutex::new(false)).unwrap();
    assert_eq!(clipboard_calls(), 3);
    assert_eq!(clipboard_last_text(), "重试正文");
}

#[test]
fn write_clipboard_exhausts_four_attempts_then_reports_occupied() {
    script_clipboard(vec![
        ClipboardScript::OpenFailed(arboard::Error::ContentNotAvailable),
        ClipboardScript::OpenFailed(arboard::Error::ClipboardNotSupported),
        ClipboardScript::WriteFailed(arboard::Error::ClipboardOccupied, false),
        ClipboardScript::OpenFailed(arboard::Error::Unknown {
            description: "synthetic platform detail".into(),
        }),
    ]);
    assert_eq!(
        write_clipboard("正文", &AtomicBool::new(false), &Mutex::new(false))
            .err()
            .unwrap(),
        "剪贴板被占用，请稍后重试"
    );
    assert_eq!(clipboard_calls(), 4);
}

#[test]
fn write_clipboard_never_writes_when_cancelled_during_open() {
    script_clipboard(vec![ClipboardScript::BeforeWriteCancelled]);
    let error = write_clipboard("正文", &AtomicBool::new(false), &Mutex::new(false)).unwrap_err();
    assert_eq!(error, "已取消接收");
    assert_eq!(clipboard_calls(), 1);
}

#[test]
fn write_clipboard_stops_retrying_once_cancelled() {
    script_clipboard(vec![
        ClipboardScript::WriteFailed(arboard::Error::ClipboardOccupied, true),
        ClipboardScript::Written,
    ]);
    assert_eq!(
        write_clipboard("正文", &AtomicBool::new(false), &Mutex::new(false))
            .err()
            .unwrap(),
        "已取消接收"
    );
    assert_eq!(clipboard_calls(), 1);
}
