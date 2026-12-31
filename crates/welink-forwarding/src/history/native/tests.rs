#![allow(clippy::unwrap_used)]

use super::*;
use std::{cell::Cell, fs::FileTimes, time::Duration};

thread_local! {
    static CLOSED: Cell<usize> = const { Cell::new(0) };
}

// The client DLL is the dependency: script its ABI without loading any engine.
unsafe extern "C" fn open_fixture(
    path: *const c_char,
    out: *mut Db,
    flags: c_int,
    vfs: *const c_char,
) -> c_int {
    if flags != SQLITE_OPEN_READONLY || !vfs.is_null() {
        return 1;
    }
    // SAFETY: connect supplies a C string and an initialized output slot.
    let path = unsafe { CStr::from_ptr(path) };
    let mode = match path.to_bytes() {
        b"open-error" => 1_u8,
        b"key-error" => 2,
        b"busy-error" => 3,
        b"history.db" => 0,
        _ => return 1,
    };
    // SAFETY: out points to the caller's writable handle slot.
    unsafe { *out = Box::into_raw(Box::new(mode)).cast() };
    c_int::from(mode == 1)
}

unsafe extern "C" fn key_fixture(db: Db, key: *const c_void, len: c_int) -> c_int {
    if len != 9 {
        return 1;
    }
    // SAFETY: The fixture owns the handle; connect borrows this many key bytes.
    let (mode, key) = unsafe {
        (
            *db.cast::<u8>(),
            std::slice::from_raw_parts(key.cast::<u8>(), 9),
        )
    };
    c_int::from(mode == 2 || key != b"synthetic")
}

unsafe extern "C" fn timeout_fixture(db: Db, timeout: c_int) -> c_int {
    // SAFETY: The handle was allocated by open_fixture and is still live.
    c_int::from(unsafe { *db.cast::<u8>() } == 3 || timeout != BUSY_TIMEOUT_MS)
}

unsafe extern "C" fn close_fixture(db: Db) -> c_int {
    // SAFETY: The handle was allocated by open_fixture and is closed once.
    let _ = unsafe { Box::from_raw(db.cast::<u8>()) };
    CLOSED.with(|count| count.set(count.get() + 1));
    0
}

unsafe extern "C" fn exec_fixture(
    _: Db,
    sql: *const c_char,
    callback: Option<Callback>,
    context: *mut c_void,
    _: *mut *mut c_char,
) -> c_int {
    // SAFETY: Database::rows passes a NUL-terminated SQL string.
    if unsafe { CStr::from_ptr(sql) } != c"SELECT 104, NULL" {
        return 1;
    }
    let mut columns = [c"104".as_ptr().cast_mut(), null_mut()];
    let Some(callback) = callback else { return 1 };
    // SAFETY: Two columns remain valid during this synchronous callback.
    unsafe { callback(context, 2, columns.as_mut_ptr(), null_mut()) }
}

fn connect(path: &CStr) -> Result<Database<()>, Failure> {
    Database::connect(
        path,
        "synthetic",
        9,
        Sqlite {
            open: open_fixture,
            set_key: key_fixture,
            timeout: timeout_fixture,
            close: close_fixture,
            exec: exec_fixture,
        },
        (),
    )
}

#[test]
fn connection_projects_nulls_and_rejects_query_errors() {
    CLOSED.with(|count| count.set(0));
    let database = connect(c"history.db").unwrap();
    assert_eq!(
        database.rows::<2>("project", "SELECT 104, NULL").unwrap(),
        [["104".to_string(), String::new()]]
    );
    for result in [
        database.rows::<1>("wrong shape", "SELECT 104, NULL"),
        database.rows::<1>("执行失败", "SELECT 1"),
        database.rows::<1>("内嵌空字符", "查询\0内容"),
    ] {
        assert_eq!(result.unwrap_err(), QUERY_FAILED);
    }
    assert_eq!(CLOSED.with(Cell::get), 0);
    drop(database);
    assert_eq!(CLOSED.with(Cell::get), 1);
}

#[test]
fn failed_open_key_and_timeout_close_partially_initialized_connections() {
    CLOSED.with(|count| count.set(0));
    for (path, expected) in [
        (
            c"open-error",
            "无法只读打开 WeLink 历史库，请检查客户端和目录权限",
        ),
        (
            c"key-error",
            "无法应用 WeLink DB Key，请在设置中检查并重新保存密钥",
        ),
        (c"busy-error", QUERY_FAILED),
    ] {
        assert_eq!(connect(path).err().unwrap().reason, expected);
    }
    assert_eq!(CLOSED.with(Cell::get), 3);
}

#[test]
fn account_directory_does_not_guess_between_existing_accounts() {
    let temp = tempfile::tempdir().unwrap();
    let older = temp.path().join("FixtureUser");
    let newer = temp.path().join("other");
    for (account, stamp) in [(&older, 1_700_000_000), (&newer, 1_800_000_000)] {
        fs::create_dir(account).unwrap();
        std::fs::File::create(account.join("history.db"))
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(stamp)),
            )
            .unwrap();
    }
    assert_eq!(
        open_with::<Database<()>>(
            "synthetic",
            || Some(temp.path().to_owned()),
            || panic!("ambiguous account must be rejected before loading the driver"),
            |_, _, _| panic!("must not open either account"),
        )
        .err(),
        Some(Cause::MultipleAccounts.failure(AMBIGUOUS_ACCOUNT))
    );
    fs::remove_file(newer.join("history.db")).unwrap();
    let result = open_with(
        "synthetic",
        || Some(temp.path().to_owned()),
        || Some(temp.path().join("wxsqlite.dll")),
        |file, _, _| {
            assert_eq!(file, older.join("history.db"));
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(
                "CREATE TABLE RecordTab(RECORD_ID, GROUPID, GROUPNAME);
                 INSERT INTO RecordTab VALUES(104, '7', 'ReD-OMP');",
            )
            .unwrap();
            Ok(db)
        },
    )
    .unwrap();
    assert_eq!(result.account, older);
    assert_eq!(result.group, "7");
    assert_eq!(result.tail().unwrap(), 104);
    assert_eq!(
        open_with::<Database<()>>(
            "synthetic",
            || Some(temp.path().to_owned()),
            || None,
            |_, _, _| panic!("missing driver must stop before opening"),
        )
        .err(),
        Some(Cause::ClientInstall.failure("未找到已安装的 WeLink 数据库组件，请检查 WeLink 安装"))
    );
}

#[test]
fn newest_driver_is_selected_within_first_supported_install_root() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    let direct = first.join("WeLink_Desktop/wxsqlite.dll");
    let nested = first.join("WeLink_Desktop/version/wxsqlite.dll");
    let later = second.join("WeLink_Desktop/wxsqlite.dll");
    for (path, stamp) in [
        (&direct, 1_700_000_000),
        (&nested, 1_750_000_000),
        (&later, 1_800_000_000),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(stamp)),
            )
            .unwrap();
    }
    let selected = driver_in(|id| {
        if id.data1 == FOLDERID_ProgramFilesX86.data1 {
            Some(first.clone())
        } else {
            Some(second.clone())
        }
    });
    assert_eq!(selected.as_deref(), Some(nested.as_path()));
}

fn entries<'a>(
    names: &'a [(&'a str, u32)],
) -> impl FnMut(&mut PROCESSENTRY32W) -> Result<bool, u32> + 'a {
    let mut queue = names.iter();
    move |entry| {
        let Some(&(name, pid)) = queue.next() else {
            return Ok(false);
        };
        entry.th32ProcessID = pid;
        entry.szExeFile.fill(0);
        for (slot, unit) in entry.szExeFile.iter_mut().zip(name.encode_utf16()) {
            *slot = unit;
        }
        Ok(true)
    }
}

#[test]
fn client_search_rejects_other_sessions_and_ignores_vanished_processes() {
    let names = [
        ("welinkpc.exe.backup", 66),
        ("welinkpc.exe", 73),
        ("WELINKPC.EXE", 79),
        ("WeLinkPC.exe", 85),
    ];
    let pid = locate_client(|| {
        find_client_pid(2, entries(&names), |pid| match pid {
            73 => Ok(1),
            79 => Err(ERROR_INVALID_PARAMETER),
            85 => Ok(2),
            _ => panic!("unrelated filename should not be inspected"),
        })
    })
    .unwrap();
    assert_eq!(pid, Some(85));

    let pid = locate_client(|| {
        find_client_pid(2, entries(&names[1..3]), |pid| {
            if pid == 73 {
                Ok(1)
            } else {
                Err(ERROR_INVALID_PARAMETER)
            }
        })
    })
    .unwrap();
    assert_eq!(pid, None);
}

#[test]
fn session_lookup_and_enumeration_failures_do_not_report_no_client() {
    let relevant = [("WELINKPC.EXE", 73)];
    assert_eq!(
        locate_client(|| find_client_pid(2, entries(&relevant), |_| Err(5))).unwrap_err(),
        CLIENT_QUERY_FAILED
    );
    assert_eq!(
        locate_client(|| find_client_pid(2, |_| Err(5), |_| panic!("no candidate"))).unwrap_err(),
        CLIENT_QUERY_FAILED
    );
}

#[test]
fn refuses_a_local_dll_that_does_not_offer_the_database_interface() {
    use windows_sys::Win32::UI::Shell::FOLDERID_System;

    let system = local_folder(&FOLDERID_System).unwrap();
    assert!(local_folder(&GUID::from_u128(0)).is_none());
    let temp = tempfile::tempdir().unwrap();
    let result = Database::open(
        &temp.path().join("history.db"),
        &system.join("kernel32.dll"),
        "synthetic",
    );
    assert_eq!(result.err(), Some(Cause::ClientInstall.failure(SDK_FAILED)));
}

#[test]
fn missing_history_does_not_probe_or_load_the_driver() {
    let temp = tempfile::tempdir().unwrap();
    let absence = open_with::<Database<()>>(
        "synthetic",
        || Some(temp.path().to_owned()),
        || panic!("no reason to load a driver without a history database"),
        |_, _, _| panic!("no usable database"),
    );
    assert_eq!(absence.err(), Some(Failure::history(NO_HISTORY)));
}
