#![allow(clippy::unwrap_used)]

use super::*;
use rusqlite::{types::ValueRef, Connection};

impl ReadRows for Connection {
    fn rows<const N: usize>(&self, _: &str, sql: &str) -> Result<Vec<[String; N]>, String> {
        let mut stmt = self.prepare(sql).map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(std::array::from_fn(|i| match row.get_ref(i).unwrap() {
                    ValueRef::Null => String::new(),
                    ValueRef::Integer(n) => n.to_string(),
                    ValueRef::Text(text) => String::from_utf8(text.to_vec()).unwrap(),
                    variant => panic!("unexpected fixture SQLite type: {variant:?}"),
                }))
            })
            .unwrap();
        Ok(rows.map(Result::unwrap).collect())
    }
}

fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE RecordTab (
            RECORD_ID INTEGER PRIMARY KEY, CONTENT VARCHAR(2500), FILELIST VARCHAR(2048),
            GROUPID VARCHAR(32), GROUPNAME VARCHAR(64), SHOWTEXT VARCHAR(700), UTCSTAMP VARCHAR(32)
        );",
    )
    .unwrap();
    db
}

fn history(db: Connection) -> History<Connection> {
    History {
        account: PathBuf::from("synthetic-account"),
        group: "7".into(),
        group_name: "redomp".into(),
        db,
    }
}

#[test]
fn chooses_the_latest_name_of_each_group_before_matching_redomp() {
    let db = fixture();
    db.execute_batch(
        "INSERT INTO RecordTab (RECORD_ID, GROUPID, GROUPNAME) VALUES
         (108, '99', 'unrelated'), (105, '7', 'renamed'), (101, '4', 'redomp'),
         (107, '20x', 'redomp'), (102, '7', 'ReD -_ Omp'), (106, '8', 'yellowomp'),
         (104, '7', 'renamed'), (103, '7', ' ReD -_OmP '), (109, '4', ' ReD -_OmP '),
         (110, '4', '');",
    )
    .unwrap();
    let history = History::select(db, PathBuf::from("synthetic-account")).unwrap();
    assert_eq!(history.group, "4");
    assert_eq!(history.group_name, " ReD -_OmP ");
    assert_eq!(history.tail().unwrap(), 110);
    assert_eq!(history.after(102).unwrap(), [109, 110]);
}

#[test]
fn does_not_fall_back_to_another_group() {
    let db = fixture();
    db.execute_batch(
        "INSERT INTO RecordTab (RECORD_ID, GROUPID, GROUPNAME) VALUES
         (1, '9', 'yellowomp'), (2, '', 'redomp'), (3, 'not-a-group-id', 'redomp'),
         (4, '7', 'redomp'), (5, '7', 'renamed');",
    )
    .unwrap();
    assert_eq!(
        History::select(db, PathBuf::new()).err().as_deref(),
        Some(NO_GROUP)
    );
}

#[test]
fn projects_ordered_records_with_cdata_and_raw_filelist() {
    // 去敏的 Windows 图片 FILELIST，采集层原样传给归档层解码。
    const IMAGE_ONLY: &str = "H4sIAAAAAAACA5WPyw7CIBRE/4W1sdb67M74SFy4Me7EENJe5UZKiWB9xX8XbWolunF5hhnmzvpGjmqv8pNiIYlJ2I5Ig2xRAjsAl8zwApjmVri3cUzpIk/2lC4hASxg5myGUsMzLaGp1a6K/hOo2tskbtUUubiwVps4COBc+lEVXGIalPGqy140OPM8e7cbvII/RfHsqXwfWm/8ZUmPB24xV6/LTpi+RpXfCsCdsG+szu445QO7DpfTyWi8mk4+5J7v6vs48HH4xPvmASFI/iGoAQAA";
    let db = fixture();
    db.execute_batch(
        "INSERT INTO RecordTab VALUES
         (104, '<msg/>', NULL, '10', 'redomp', NULL, '1700000000004'),
         (103, '<![CDATA[first
second]]><![CDATA[ignored]]>', NULL, '10', 'redomp', '', '1700000000003'),
         (101, '<![CDATA[not shown]]>', NULL, '10', 'redomp', 'hello', '1700000000001'),
         (102, 'plain content is not forwarded as text', NULL, '10', 'redomp', NULL, '1700000000002'),
         (105, '<msg/>', NULL, '20', 'other', 'unrelated', '1700000000005');",
    )
    .unwrap();
    db.execute(
        "UPDATE RecordTab SET FILELIST=? WHERE RECORD_ID=104",
        [IMAGE_ONLY],
    )
    .unwrap();
    let history = History::select(db, PathBuf::new()).unwrap();
    let messages = history.messages(&[104, 102, 101, 103]).unwrap();
    let projection: Vec<_> = messages
        .iter()
        .map(|m| (m.id, m.time, m.text.as_str(), m.files.as_str()))
        .collect();
    assert_eq!(
        projection,
        [
            (101, 1_700_000_000_001, "hello", ""),
            (102, 1_700_000_000_002, "", ""),
            (103, 1_700_000_000_003, "first\nsecond", ""),
            (104, 1_700_000_000_004, "", IMAGE_ONLY),
        ]
    );
    assert!(history.messages(&[101, 105]).is_err());
    assert!(history.messages(&[101, 106]).is_err());
}

#[test]
fn group_name_matching_ignores_case_separators_and_bom_only() {
    for name in [
        "redomp",
        "REDOMP",
        " ReD -_ Omp ",
        "\u{feff}redomp",
        "r\te\ndomp",
    ] {
        assert!(is_forwarding_group_name(name), "{name:?}");
    }
    for name in ["", "redom", "redompp", "xredomp", "redomp1", "yellowomp"] {
        assert!(!is_forwarding_group_name(name), "{name:?}");
    }
}

#[test]
fn record_ids_must_be_positive_numbers() {
    assert_eq!(record_id("1").unwrap(), 1);
    assert_eq!(record_id("18446744073709551615").unwrap(), u64::MAX);
    for value in ["", "0", "-1", " 1", "1 ", "1a", "99999999999999999999999"] {
        assert_eq!(
            record_id(value).err().as_deref(),
            Some(QUERY_FAILED),
            "{value:?}"
        );
    }
}

#[test]
fn empty_history_and_invalid_message_requests_do_not_advance() {
    let history = history(fixture());
    assert_eq!(history.tail().unwrap(), 0);
    assert!(history.after(0).unwrap().is_empty());
    assert_eq!(history.messages(&[]).err().as_deref(), Some(INVALID_IDS));
    assert_eq!(history.messages(&[0]).err().as_deref(), Some(INVALID_IDS));
    assert_eq!(
        history.messages(&[3, 0]).err().as_deref(),
        Some(INVALID_IDS)
    );
    assert_eq!(
        history.messages(&[9]).err().as_deref(),
        Some("待发记录缺失，已保留待发编号")
    );
}

#[test]
fn message_projection_handles_empty_time_unclosed_cdata_and_bad_time() {
    let db = fixture();
    db.execute_batch(
        "INSERT INTO RecordTab VALUES
         (1, '<![CDATA[unclosed', '', '7', 'redomp', '', ''),
         (2, '<![CDATA[body]]>', '', '7', 'redomp', '', 'not-a-time'),
         (3, 'plain', '', '7', 'redomp', NULL, '1000');",
    )
    .unwrap();
    let history = history(db);
    let messages = history.messages(&[1, 3]).unwrap();
    assert_eq!(messages[0].time, 0);
    assert_eq!(messages[0].text, "");
    assert_eq!(messages[1].time, 1000);
    assert_eq!(history.messages(&[2]).err().as_deref(), Some(QUERY_FAILED));
    // Repeating an id cannot be satisfied by a single stored row.
    assert!(history.messages(&[3, 3]).is_err());
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn native_open_rejects_an_empty_key_before_touching_the_client() {
    assert_eq!(
        History::open(" \t ").err().as_deref(),
        Some("未配置 WeLink DB Key，请前往设置")
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn native_database_open_reports_missing_component_and_bad_path() {
    use std::os::windows::ffi::OsStringExt;

    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("history.db");
    let missing_dll = root.path().join("missing-component.dll");
    assert_eq!(
        native::Database::open(&database, &missing_dll, "synthetic")
            .err()
            .as_deref(),
        Some(native::SDK_FAILED)
    );
    let invalid_utf8 = PathBuf::from(std::ffi::OsString::from_wide(&[0xD800]));
    assert_eq!(
        native::Database::open(&invalid_utf8, &missing_dll, "synthetic")
            .err()
            .as_deref(),
        Some(native::NO_HISTORY)
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn native_path_helpers_classify_local_layouts() {
    use std::{path::Path, time::SystemTime};

    assert!(native::local_fixed_path(Path::new(r"C:\Windows")));
    assert!(!native::local_fixed_path(Path::new(r"\\server\share\file")));
    assert!(!native::local_fixed_path(Path::new("relative\\file")));
    assert!(!native::local_fixed_path(Path::new(r"C:file")));

    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("child");
    std::fs::create_dir(&directory).unwrap();
    let file = directory.join("history.db");
    std::fs::write(&file, b"synthetic").unwrap();
    assert!(native::plain_directory(&directory));
    assert!(!native::plain_directory(&file));
    assert!(!native::plain_directory(&root.path().join("missing")));
    assert!(native::candidate(file.clone()).is_some());
    assert!(native::candidate(directory.clone()).is_none());
    assert!(native::candidate(root.path().join("missing")).is_none());

    let found = native::child_files(root.path(), "history.db");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, file);
    assert!(native::child_files(&file, "history.db").is_empty());

    let mut older = file.clone();
    let newer = root.path().join("newer.db");
    std::fs::write(&newer, b"newer").unwrap();
    {
        use std::{fs::FileTimes, time::SystemTime};
        let stamp = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stamp))
            .unwrap();
        older = newer.clone();
        std::fs::File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stamp + std::time::Duration::from_secs(60)))
            .unwrap();
    }
    let entries = [
        (file.clone(), SystemTime::UNIX_EPOCH),
        (
            newer.clone(),
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2),
        ),
    ];
    assert_eq!(native::newest(entries.iter()).unwrap(), &newer);
    // Equal stamps keep the first entry, matching directory enumeration order.
    let equal = [
        (file.clone(), SystemTime::UNIX_EPOCH),
        (newer.clone(), SystemTime::UNIX_EPOCH),
    ];
    assert_eq!(native::newest(equal.iter()).unwrap(), &file);
}
