use super::{is_forwarding_group_name, native, ReadRows};
use crate::{credentials, greene_trans::local_path};
use jchtools_foundation::realtest::log;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read as _},
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
    UI::Shell::FOLDERID_RoamingAppData,
};

const NOT_QUIET: &str = "无法确认 WeLink 已退出且历史库稳定，未验证";
const HISTORY_UNAVAILABLE: &str = "核准账号的本机 WeLink 历史库不可用，未验证";
const DRIVER_UNAVAILABLE: &str = "无法核实本机 WeLink 数据库组件及获准摘要，未验证";
const KEY_UNAVAILABLE: &str = "当前用户保存的 WeLink DB Key 不可用，未验证";
const QUERY_FAILED: &str = "WeLink 历史库只读结构或群身份检查未能完成";

pub(crate) fn verify() -> Result<(), &'static str> {
    const TARGET: &str = "缺少有效的 WeLink 核准账号目录或稳定群 ID，未验证";
    let account = env::var("REALTEST_WELINK_ACCOUNT").map_err(|_| TARGET)?;
    let group = env::var("REALTEST_WELINK_GROUP").map_err(|_| TARGET)?;
    if !valid_account(&account) || !valid_group(&group) {
        return Err(TARGET);
    }
    let expected = env::var("REALTEST_WELINK_DRIVER_SHA256").map_err(|_| DRIVER_UNAVAILABLE)?;
    let digest = digest_bytes(&expected).ok_or(DRIVER_UNAVAILABLE)?;

    crate::service::check_platform().map_err(|_| "仅支持 Windows 11 x64，未验证 WeLink 历史库")?;
    let _forwarding = crate::service::Lease::try_acquire()
        .map_err(|_| NOT_QUIET)?
        .ok_or(NOT_QUIET)?;
    let file = native::local_folder(&FOLDERID_RoamingAppData)
        .ok_or(HISTORY_UNAVAILABLE)?
        .join("WeLink_Desktop")
        .join("appdata")
        .join("IM")
        .join(account)
        .join("history.db");
    // 不允许写入或替换，直到 SQLite 的只读连接关闭。
    let _history = pin_read_only(&file).ok_or(HISTORY_UNAVAILABLE)?;
    require_quiet(&file)?;
    let uri = immutable_uri(&file).ok_or(HISTORY_UNAVAILABLE)?;

    log("WeLink：核对已安装数据库组件的获准摘要");
    let dll = native::driver_path().ok_or(DRIVER_UNAVAILABLE)?;
    let mut driver = pin_read_only(&dll).ok_or(DRIVER_UNAVAILABLE)?;
    let mut sha = Sha256::new();
    let mut buf = [0; 16_384];
    loop {
        let n = driver.read(&mut buf).map_err(|_| DRIVER_UNAVAILABLE)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    if sha.finalize()[..] != digest[..] {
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
    drop(driver);

    log("WeLink：已只读打开，仅核对必要结构及核准群身份");
    let result = db.inspect(|| {
        db.rows::<1>(
            "realtest_readonly_policy",
            "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;",
        )
        .map_err(|_| QUERY_FAILED)?;
        verify_group(&db, &group)
    });
    drop(db);
    require_quiet(&file)?;
    result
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

fn digest_bytes(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(digest)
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

fn require_quiet(path: &Path) -> Result<(), &'static str> {
    if !matches!(native::client_stopped(), Ok(true)) {
        return Err(NOT_QUIET);
    }
    // immutable 不会重放 journal，也不会与 WAL 写入方同步。
    for sidecar in ["history.db-wal", "history.db-shm", "history.db-journal"] {
        if !matches!(fs::symlink_metadata(path.with_file_name(sidecar)), Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            return Err(NOT_QUIET);
        }
    }
    Ok(())
}

fn verify_group(db: &impl ReadRows, group: &str) -> Result<(), &'static str> {
    let schema = db.rows::<1>(
        "realtest_history_structure",
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name='RecordTab' COLLATE NOCASE AND type='table')
         AND (SELECT count(*) FROM pragma_table_info('RecordTab', 'main') WHERE upper(name) IN
              ('RECORD_ID','GROUPID','GROUPNAME','UTCSTAMP','SHOWTEXT','CONTENT','FILELIST'))=7",
    ).map_err(|_| QUERY_FAILED)?;
    if !matches!(schema.as_slice(), [[ok]] if ok == "1") {
        return Err("WeLink 历史库缺少所需记录结构");
    }
    // group 已限制为 ASCII 数字；不查询消息正文、附件或转发游标。
    let sql = format!(
        "SELECT GROUPID,GROUPNAME FROM main.RecordTab WHERE GROUPID='{group}' COLLATE BINARY ORDER BY RECORD_ID DESC LIMIT 1"
    );
    let rows = db
        .rows::<2>("realtest_history_group", &sql)
        .map_err(|_| QUERY_FAILED)?;
    if matches!(rows.as_slice(), [[id, name]] if id == group && is_forwarding_group_name(name)) {
        Ok(())
    } else {
        Err("历史库中最新群身份与核准的 redomp 群不一致")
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
        assert!(digest_bytes("not a digest").is_none());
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
        assert_eq!(verify_group(&db, "8"), Err("WeLink 历史库缺少所需记录结构"));
        db.execute_batch(
            "ALTER TABLE RecordTab ADD COLUMN UTCSTAMP TEXT;
             ALTER TABLE RecordTab ADD COLUMN SHOWTEXT TEXT;
             ALTER TABLE RecordTab ADD COLUMN CONTENT TEXT;
             ALTER TABLE RecordTab ADD COLUMN FILELIST TEXT;",
        )
        .unwrap();
        assert_eq!(
            verify_group(&db, "7"),
            Err("历史库中最新群身份与核准的 redomp 群不一致")
        );
        assert_eq!(verify_group(&db, "8"), Ok(()));
    }
}
