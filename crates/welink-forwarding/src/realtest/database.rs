use super::{is_forwarding_group_name, native, ReadRows};
use crate::{credentials, greene_trans::local_path};
use jchtools_foundation::realtest::log;
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read as _},
    os::windows::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

#[path = "driver.rs"]
mod driver;

const NOT_QUIET: &str = "无法确认 WeLink 已退出且历史库稳定，未验证";
const HISTORY_UNAVAILABLE: &str = "无法确认唯一可用的本机 WeLink 历史库，未验证";
const DRIVER_UNAVAILABLE: &str = "无法核实已安装 WeLink 数据库组件的发布者签名，未验证";
const KEY_UNAVAILABLE: &str = "当前用户保存的 WeLink DB Key 不可用，未验证";
const QUERY_FAILED: &str = "WeLink 历史库只读结构或群身份检查未能完成，未验证";
const STRUCTURE_UNAVAILABLE: &str = "WeLink 历史库缺少所需记录结构，未验证";
const GROUP_UNAVAILABLE: &str = "无法确认唯一且当前仍匹配 redomp 的群身份，未验证";

pub(crate) fn verify() -> Result<(), &'static str> {
    crate::service::check_platform().map_err(|_| "仅支持 Windows 11 x64，未验证 WeLink 历史库")?;
    let _forwarding = crate::service::Lease::try_acquire()
        .map_err(|_| NOT_QUIET)?
        .ok_or(NOT_QUIET)?;
    require_client_stopped()?;
    let root = native::history_root().ok_or(HISTORY_UNAVAILABLE)?;
    let file = unique_history(&root).ok_or(HISTORY_UNAVAILABLE)?;
    // 不允许写入或替换，直到 SQLite 的只读连接关闭。
    let _history = pin_read_only(&file).ok_or(HISTORY_UNAVAILABLE)?;
    require_quiet(&file)?;
    let uri = immutable_uri(&file).ok_or(HISTORY_UNAVAILABLE)?;

    log("WeLink：核对已安装数据库组件的发布者签名");
    let dll = native::driver_path().ok_or(DRIVER_UNAVAILABLE)?;
    let driver_file = pin_read_only(&dll).ok_or(DRIVER_UNAVAILABLE)?;
    if !driver::trusted_publisher(&dll, &driver_file) {
        return Err(DRIVER_UNAVAILABLE);
    }

    log("WeLink：检查当前用户受保护的数据库凭据可用性");
    let key_path = credentials::realtest_key_path().map_err(|_| KEY_UNAVAILABLE)?;
    let protected = pin_read_only(&key_path).ok_or(KEY_UNAVAILABLE)?;
    let mut blob = Vec::new();
    protected
        .take(64 * 1024 + 1)
        .read_to_end(&mut blob)
        .map_err(|_| KEY_UNAVAILABLE)?;
    if blob.len() > 64 * 1024 {
        return Err(KEY_UNAVAILABLE);
    }
    let key = credentials::unprotect(&blob).map_err(|_| KEY_UNAVAILABLE)?;
    require_quiet(&file)?;
    log("WeLink：仅尝试无旁路文件的只读打开");
    let db = native::Database::open_immutable(&uri, &dll, key.as_str())
        .map_err(|_| "WeLink 组件未能以受限只读模式打开历史库，未验证")?;
    drop(key);

    log("WeLink：已只读打开，仅核对必要结构及目标群身份");
    let result = db.inspect(|| {
        db.rows::<1>(
            "realtest_readonly_policy",
            "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;",
        )
        .map_err(|_| QUERY_FAILED)?;
        verify_group(&db)
    });
    drop(db);
    drop(driver_file);
    require_quiet(&file)?;
    if unique_history(&root).as_deref() != Some(file.as_path()) {
        return Err(HISTORY_UNAVAILABLE);
    }
    result
}

fn unique_history(root: &Path) -> Option<PathBuf> {
    if !native::plain_directory(root) {
        return None;
    }
    let mut found = None;
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let metadata = entry.metadata().ok()?;
        if native::reparse(&metadata) {
            return None;
        }
        if !metadata.is_dir() {
            continue;
        }
        let history = entry.path().join("history.db");
        match fs::symlink_metadata(&history) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && !native::reparse(&meta) => {}
            _ => return None,
        }
        if found.is_some() || !entry.file_name().to_str().is_some_and(valid_account) {
            return None;
        }
        found = Some(history);
    }
    found
}

fn valid_account(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && !value.ends_with('.')
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
        && !value.split('.').next().is_some_and(|stem| {
            ["CON", "PRN", "AUX", "NUL"]
                .into_iter()
                .any(|name| stem.eq_ignore_ascii_case(name))
                || stem.get(..3).is_some_and(|prefix| {
                    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                        && matches!(
                            &stem[3..],
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                })
        })
}

fn valid_group(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.bytes().any(|byte| byte != b'0')
}

fn immutable_uri(path: &Path) -> Option<CString> {
    let mut uri = url::Url::from_file_path(path).ok()?;
    if uri.host().is_some() {
        return None;
    }
    uri.set_query(Some("mode=ro&immutable=1"));
    CString::new(uri.as_str()).ok()
}

fn pin_read_only(path: &Path) -> Option<File> {
    if !native::local_fixed_path(path) || !path.parent().is_some_and(native::plain_directory) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file()
        && !native::reparse(&metadata)
        && local_path::final_path(&file).is_some_and(|actual| local_path::same_path(path, &actual)))
    .then_some(file)
}

fn require_client_stopped() -> Result<(), &'static str> {
    match native::client_stopped() {
        Ok(true) => Ok(()),
        _ => Err(NOT_QUIET),
    }
}

fn require_quiet(path: &Path) -> Result<(), &'static str> {
    require_client_stopped()?;
    // immutable 不会重放 journal，也不会与 WAL 写入方同步。
    for sidecar in ["history.db-wal", "history.db-shm", "history.db-journal"] {
        if !matches!(fs::symlink_metadata(path.with_file_name(sidecar)), Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            return Err(NOT_QUIET);
        }
    }
    Ok(())
}

fn verify_group(db: &impl ReadRows) -> Result<(), &'static str> {
    let schema = db
        .rows::<1>(
            "realtest_history_structure",
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name='RecordTab' COLLATE NOCASE
                       AND type='table' AND sql LIKE 'CREATE TABLE %')
         AND (SELECT count(*) FROM pragma_table_info('RecordTab', 'main') WHERE upper(name) IN
              ('RECORD_ID','GROUPID','GROUPNAME','UTCSTAMP','SHOWTEXT','CONTENT','FILELIST'))=7",
        )
        .map_err(|_| QUERY_FAILED)?;
    if !matches!(schema.as_slice(), [[ok]] if ok == "1") {
        return Err(STRUCTURE_UNAVAILABLE);
    }

    // 使用产品的群名匹配规则，但不按新旧猜测多个匹配 ID；只读取群身份元数据。
    let candidates = db
        .rows::<3>(
            "realtest_history_group_candidates",
            "SELECT DISTINCT GROUPID COLLATE BINARY, GROUPNAME COLLATE BINARY,
                    instr(GROUPID, char(0)) + instr(GROUPNAME, char(0))
             FROM main.RecordTab WHERE lower(GROUPNAME) LIKE '%r%e%d%o%m%p%'",
        )
        .map_err(|_| QUERY_FAILED)?;
    let mut group: Option<String> = None;
    for [id, name, nul] in candidates {
        if !is_forwarding_group_name(&name) {
            continue;
        }
        if nul != "0" || !valid_group(&id) {
            return Err(GROUP_UNAVAILABLE);
        }
        match group.as_deref() {
            Some(known) if known != id.as_str() => return Err(GROUP_UNAVAILABLE),
            Some(_) => {}
            None => group = Some(id),
        }
    }
    let group = group.ok_or(GROUP_UNAVAILABLE)?;

    // group 已限制为 ASCII 数字；核对最新身份，拒绝改名和同一记录序号下的冲突名称。
    let sql = format!(
        "SELECT DISTINCT GROUPNAME COLLATE BINARY, instr(GROUPNAME, char(0)) FROM main.RecordTab
         WHERE GROUPID='{group}' COLLATE BINARY AND RECORD_ID=(
            SELECT max(RECORD_ID) FROM main.RecordTab WHERE GROUPID='{group}' COLLATE BINARY
         ) LIMIT 2"
    );
    let rows = db
        .rows::<2>("realtest_history_group", &sql)
        .map_err(|_| QUERY_FAILED)?;
    if matches!(rows.as_slice(), [[name, nul]] if nul == "0" && is_forwarding_group_name(name)) {
        Ok(())
    } else {
        Err(GROUP_UNAVAILABLE)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use rusqlite::{Connection, Error, ErrorCode, OpenFlags};

    #[test]
    fn rejects_redirected_paths_and_malformed_identifiers() {
        for account in [
            "",
            "..",
            "acct\\sibling",
            "acct:stream",
            "LPT¹.txt",
            "acct.",
        ] {
            assert!(!valid_account(account));
        }
        for group in ["", "0", "7' OR 1=1 --", "７"] {
            assert!(!valid_group(group));
        }
    }

    #[test]
    fn uri_opens_only_the_intended_database_without_writing_sidecars() {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("Synthetic%3Fmode=rw.db");
        let setup = Connection::open(&file).unwrap();
        setup
            .execute_batch("CREATE TABLE marker (id INTEGER); INSERT INTO marker VALUES (7);")
            .unwrap();
        drop(setup);

        let uri = immutable_uri(&file).unwrap();
        let db = Connection::open_with_flags(
            uri.to_str().unwrap(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap();
        assert_eq!(
            db.query_row("SELECT id FROM marker", [], |row| row.get::<_, i32>(0))
                .unwrap(),
            7
        );
        assert!(matches!(
            db.execute("UPDATE marker SET id=8", []),
            Err(Error::SqliteFailure(error, _)) if error.code == ErrorCode::ReadOnly
        ));
        drop(db);
        assert_eq!(fs::read_dir(workspace.path()).unwrap().count(), 1);
    }

    #[test]
    fn checks_complete_structure_and_latest_name_for_exact_group() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE RecordTab (RECORD_ID INTEGER PRIMARY KEY, GROUPID TEXT, GROUPNAME TEXT);
             INSERT INTO RecordTab (RECORD_ID,GROUPID,GROUPNAME) VALUES
               (1,'7','redomp'), (2,'7','renamed'), (3,'8','ReD -_ Omp');",
        )
        .unwrap();
        assert_eq!(verify_group(&db), Err(STRUCTURE_UNAVAILABLE));
        db.execute_batch(
            "ALTER TABLE RecordTab ADD COLUMN UTCSTAMP TEXT;
             ALTER TABLE RecordTab ADD COLUMN SHOWTEXT TEXT;
             ALTER TABLE RecordTab ADD COLUMN CONTENT TEXT;
             ALTER TABLE RecordTab ADD COLUMN FILELIST TEXT;",
        )
        .unwrap();
        assert_eq!(verify_group(&db), Err(GROUP_UNAVAILABLE));
        db.execute("DELETE FROM RecordTab WHERE GROUPID='8'", [])
            .unwrap();
        assert_eq!(verify_group(&db), Err(GROUP_UNAVAILABLE));
        db.execute(
            "UPDATE RecordTab SET GROUPNAME='ReD -_ Omp' WHERE RECORD_ID=2",
            [],
        )
        .unwrap();
        assert_eq!(verify_group(&db), Ok(()));
    }
}
