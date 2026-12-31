//! 只有持组锁的写入入口可以提交迁移；读取入口只选择已提交的目录或原件。
use rusqlite::{backup::{Backup, StepResult}, Connection, OpenFlags};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Group {
    Config,
    ScheduledTasks,
    Meeting,
    CodeAgentSharing,
    CrossClipboard,
    WeLink,
    FileTasks,
}

use Member::{Database, FileEntry, Folder};

enum Member {
    Database(&'static str),
    FileEntry(&'static str),
    Folder(&'static str, fn(&Path) -> bool),
    TaskFolder,
}

impl Member {
    fn name(&self) -> &'static str {
        match self {
            Database(name) | FileEntry(name) | Folder(name, _) => name,
            Self::TaskFolder => "tasks",
        }
    }
}

impl Group {
    fn destination(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::ScheduledTasks => "data/scheduled-tasks",
            Self::Meeting => "data/meeting-booking",
            Self::CodeAgentSharing => "data/codeagent-sharing",
            Self::CrossClipboard => "data/cross-clipboard",
            Self::WeLink => "data/welink-forwarding",
            Self::FileTasks => "data/file-tasks",
        }
    }

    fn members(self) -> &'static [Member] {
        match self {
            Self::Config => &[
                Database("config.sqlite3"),
                Folder("snap-ocr", |path| path.file_name().is_some_and(|name| name == "settings.json")),
            ],
            Self::ScheduledTasks => &[
                Database("scheduled-tasks.sqlite3"),
                FileEntry("scheduled-tasks-results.json"),
                Folder("scheduled-tasks-logs", |path| {
                    path.extension().is_some_and(|ext| ext == "log")
                        && path.file_stem().and_then(|stem| stem.to_str())
                            .is_some_and(|stem| stem.parse::<i64>().is_ok())
                }),
            ],
            Self::Meeting => &[Database("meeting.sqlite3")],
            Self::CodeAgentSharing => &[
                Database("codeagent-sharing.sqlite3"), Database("sharing-usage.sqlite3"),
                FileEntry("sharing-local-retry.json"), Database("sharing-pending.sqlite3"),
            ],
            Self::CrossClipboard => &[FileEntry("cross-clipboard.json")],
            Self::WeLink => &[
                FileEntry("welink-forwarding-db-key.dpapi"),
                Folder("welink-forwarding", |path| path.file_name().and_then(|name| name.to_str())
                    .is_some_and(|name| matches!(name, "pending.json" | "summary.json")
                        || (name.starts_with("omp_welink_") && name.ends_with(".zip")))),
            ],
            Self::FileTasks => &[Member::TaskFolder],
        }
    }

    fn legacy_lock(self) -> Option<&'static str> {
        match self {
            Self::Config | Self::CodeAgentSharing => Some("codeagent-service.lock"),
            Self::Meeting => Some("meeting.lock"),
            Self::ScheduledTasks => Some("scheduled-tasks-service.lock"),
            Self::CrossClipboard => Some("cross-clipboard.lock"),
            Self::FileTasks => Some("organizer.lock"),
            _ => None,
        }
    }
}

const MARKER: &str = ".migration";

// 旧写入者若因迁移失败继续工作，直到该进程退出前不能让另一入口提交流向。
// 按独立组保留共享租约，不把一个业务的故障扩大到其余业务。
static LEGACY: LazyLock<Mutex<HashMap<PathBuf, File>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 登录、命令和首帧只读入口：不创建目录、数据库或迁移锁。
pub fn read_group_dir(root: &Path, group: Group) -> Result<PathBuf, String> {
    let destination = root.join(group.destination());
    if committed(&destination, group)? {
        return Ok(destination);
    }
    if has_source(root, group)? && !source_has_primary(root, group)? {
        return Err(failed("发现历史关联文件但缺少业务数据库"));
    }
    Ok(root.to_path_buf())
}

/// 普通前台或显式业务操作使用；入口之间按组串行提交。
pub fn group_dir(root: &Path, group: Group) -> Result<PathBuf, String> {
    select(root, group, |from, to| fs::rename(from, to))
}

fn select(
    root: &Path,
    group: Group,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<PathBuf, String> {
    let destination = root.join(group.destination());
    if committed(&destination, group)? {
        return Ok(destination);
    }
    let name = group.destination().rsplit('/').next().unwrap_or(group.destination());
    if metadata(root)?.is_some_and(|meta| !meta.is_dir()) {
        return Err(failed("用户状态根不是目录"));
    }
    fs::create_dir_all(root).map_err(failed)?;
    let serial = lock_file(&root.join(format!(".migrate-{name}.lock")), true)?;
    serial.lock().map_err(failed)?;
    if committed(&destination, group)? {
        return Ok(destination);
    }
    if metadata(&destination)?.is_some_and(|meta| meta.is_dir()) && is_empty_directory(&destination)? {
        fs::remove_dir(&destination).map_err(failed)?;
    }
    let lease_path = root.join(format!(".legacy-{name}.lock"));
    if LEGACY.lock().map_err(failed)?.contains_key(&lease_path) {
        return Ok(root.to_path_buf());
    }
    let lease = lock_file(&lease_path, true)?;
    let result = match lease.try_lock() {
        Ok(()) => migrate(root, &destination, group, publish),
        Err(fs::TryLockError::WouldBlock) => Err(MigrationError::Deferred("旧业务数据仍有使用者".into())),
        Err(fs::TryLockError::Error(error)) => return Err(failed(error)),
    };
    let error = match result {
        Ok(()) => {
            tracing::info!(event = "state_migration_committed", group = ?group, version = 1, "业务数据选择已提交");
            return Ok(destination);
        }
        Err(MigrationError::TaskDatabase(error)) => {
            tracing::error!(event = "state_migration_task_failed", group = ?group, reason = %crate::logging::safe_error(&error), "无法核实旧任务数据库，未提交迁移，保留原件");
            return Err(error);
        }
        Err(MigrationError::Deferred(error)) => error,
    };
    // 无旧成员时没有可回退的来源；不要在旧位置新建空库。
    if !has_source(root, group)? || !source_has_primary(root, group)? {
        return Err(error);
    }
    for member in group.members() {
        if let Database(name) = member {
            let path = root.join(name);
            if metadata(&path)?.is_some() {
                let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(failed)?;
                db.busy_timeout(Duration::ZERO).map_err(failed)?;
                validate_schema(&db, group, name)?;
            }
        }
    }
    // 原件仍在时仅在有稳定的租约后才交给调用者。按共同的串行锁顺序降级。
    drop(lease);
    let lease = lock_file(&lease_path, false)?;
    lease.lock_shared().map_err(failed)?;
    LEGACY.lock().map_err(failed)?.insert(lease_path, lease);
    tracing::warn!(event = "state_migration_deferred", group = ?group, reason = %crate::logging::safe_error(&error), "未迁移业务数据，继续使用原件；全部入口退出后可重试");
    Ok(root.to_path_buf())
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("无法核实或迁移用户数据：{error}")
}

fn lock_file(path: &Path, create: bool) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    if metadata(path)?.is_some_and(|meta| !meta.is_file()) {
        return Err(failed("迁移锁不是普通文件"));
    }
    let file = options.read(true).write(true).create(create).open(path).map_err(failed)?;
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(failed("迁移锁不是普通文件"));
    }
    Ok(file)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            let is_link = {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
            };
            #[cfg(not(windows))]
            let is_link = meta.is_symlink();
            if is_link {
                return Err(failed("数据路径不能是重解析点或链接"));
            }
            Ok(Some(meta))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

fn marker_header(group: Group) -> String {
    format!("version=1\nsource=.\ntarget={}\nstate=committed\n", group.destination())
}

fn committed(destination: &Path, group: Group) -> Result<bool, String> {
    if let Some(parent) = destination.parent() {
        if metadata(parent)?.is_some_and(|meta| !meta.is_dir()) {
            return Err(failed("业务数据父路径不是目录"));
        }
    }
    let Some(meta) = metadata(destination)? else { return Ok(false) };
    let marker = destination.join(MARKER);
    if !meta.is_dir() || !metadata(&marker)?.is_some_and(|meta| meta.is_file()) {
        // 迁移记录被清理后目标目录可能只剩空壳，里面没有业务数据，可以丢弃重建；
        // 有内容的目录归属不明，仍然拒绝。
        if meta.is_dir() && is_empty_directory(destination)? {
            return Ok(false);
        }
        return Err(failed("目标数据存在但未确认迁移提交"));
    }
    let record = fs::read_to_string(marker).map_err(failed)?;
    let files = record.strip_prefix(&marker_header(group)).ok_or_else(|| failed("迁移记录无效"))?;
    for name in files.lines() {
        if !group.members().iter().any(|member| matches!(member, Database(db) if *db == name))
            || !metadata(&destination.join(name))?.is_some_and(|meta| meta.is_file())
        {
            return Err(failed("已迁移的原数据库不存在或记录无效，未创建空库"));
        }
    }
    Ok(true)
}

fn is_empty_directory(path: &Path) -> Result<bool, String> {
    let mut entries = fs::read_dir(path).map_err(failed)?;
    entries.next().transpose().map_err(failed).map(|entry| entry.is_none())
}

fn source_has_primary(root: &Path, group: Group) -> Result<bool, String> {
    let required = match group {
        Group::ScheduledTasks => "scheduled-tasks.sqlite3",
        Group::Meeting => "meeting.sqlite3",
        _ => return Ok(true),
    };
    Ok(metadata(&root.join(required))?.is_some_and(|meta| meta.is_file()))
}

fn has_source(root: &Path, group: Group) -> Result<bool, String> {
    let mut found = false;
    for member in group.members() {
        let name = member.name();
        let expected = metadata(&root.join(name))?;
        if let Some(meta) = expected {
            let folder = matches!(member, Folder(..) | Member::TaskFolder);
            if (folder && !meta.is_dir()) || (!folder && !meta.is_file())
            {
                return Err(failed("原数据路径类型不符"));
            }
            found = true;
        } else if matches!(member, Database(_)) {
            for suffix in ["-wal", "-journal"] {
                if metadata(&root.join(format!("{name}{suffix}")))?.is_some() {
                    return Err(failed("仅发现 SQLite 事务文件，未创建空库"));
                }
            }
        }
    }
    Ok(found)
}

enum MigrationError {
    Deferred(String),
    TaskDatabase(String),
}

impl From<String> for MigrationError {
    fn from(error: String) -> Self {
        Self::Deferred(error)
    }
}

fn migrate(
    root: &Path,
    destination: &Path,
    group: Group,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), MigrationError> {
    let mut legacy_lock = None;
    if has_source(root, group)? {
        if !source_has_primary(root, group)? {
            return Err(failed("发现历史关联文件但缺少业务数据库，未创建空库").into());
        }
        if let Some(path) = group.legacy_lock().map(|name| root.join(name)) {
            // 即使尚无旧锁文件也要抢占，禁止旧版在快照期间进入。
            let guard = lock_file(&path, true)?;
            guard.try_lock().map_err(failed)?;
            legacy_lock = Some(guard);
        }
    }
    let parent = destination.parent().ok_or_else(|| failed("目标目录无父目录"))?;
    fs::create_dir_all(parent).map_err(failed)?;
    let name = destination.file_name().and_then(|name| name.to_str()).ok_or_else(|| failed("目标目录命名无效"))?;
    let stage = parent.join(format!(".migrate-{name}-v1"));
    let preparing = marker_header(group).replace("state=committed\n", "state=preparing\n");
    if let Some(existing) = metadata(&stage)? {
        let marker = stage.join(MARKER);
        if !existing.is_dir() || !metadata(&marker)?.is_some_and(|meta| meta.is_file()) {
            return Err(failed("迁移暂存目录归属不明，未移除原目录").into());
        }
        let record = fs::read_to_string(&marker).map_err(failed)?;
        if record != preparing && !record.starts_with(&marker_header(group)) {
            return Err(failed("迁移暂存记录无效，未移除原目录").into());
        }
        fs::remove_dir_all(&stage).map_err(failed)?;
    }
    let preparing_dir = tempfile::Builder::new().prefix(".state-migration-").tempdir_in(parent).map_err(failed)?;
    sync_marker(&preparing_dir.path().join(MARKER), &preparing)?;
    fs::rename(preparing_dir.path(), &stage).map_err(failed)?;
    // 直到整体替换阶段为止，阶段记录始终可读；进程中断后只回收本组暂存。
    let result = (|| {
        let mut manifest = marker_header(group);
        let mut databases = Vec::new();
        for member in group.members() {
            let name = member.name();
            let original = root.join(name);
            if metadata(&original)?.is_none() {
                continue;
            }
            let target = stage.join(name);
            match member {
                Database(_) => {
                    databases.push(snapshot(&original, &target, group, name)?);
                    manifest.push_str(name);
                    manifest.push('\n');
                }
                FileEntry(_) => copy(&original, &target)?,
                Folder(_, include) => {
                    fs::create_dir(&target).map_err(failed)?;
                    for entry in fs::read_dir(&original).map_err(failed)? {
                        let entry = entry.map_err(failed)?;
                        let source = entry.path();
                        if include(&source) {
                            copy(&source, &target.join(entry.file_name()))?;
                        }
                    }
                }
                Member::TaskFolder => {
                    fs::create_dir(&target).map_err(failed)?;
                    for entry in fs::read_dir(&original).map_err(failed)? {
                        let entry = entry.map_err(failed)?;
                        if !entry.file_type().map_err(failed)?.is_dir() {
                            continue;
                        }
                        let task = entry.path();
                        let source = task.join("task.sqlite3");
                        let inaccessible = |error: String| {
                            MigrationError::TaskDatabase(format!("旧任务数据库 {}：{error}", source.display()))
                        };
                        if !metadata(&task).map_err(inaccessible)?.is_some_and(|meta| meta.is_dir()) {
                            return Err(inaccessible(failed("任务数据路径不是普通目录")));
                        }
                        if metadata(&source).map_err(inaccessible)?.is_none() {
                            continue;
                        }
                        let target = target.join(entry.file_name());
                        fs::create_dir(&target).map_err(failed)?;
                        databases.push(snapshot(&source, &target.join("task.sqlite3"), group, "task.sqlite3")
                            .map_err(inaccessible)?);
                    }
                }
            }
        }
        let mut receipt = tempfile::NamedTempFile::new_in(&stage).map_err(failed)?;
        receipt.write_all(manifest.as_bytes()).map_err(failed)?;
        receipt.as_file().sync_all().map_err(failed)?;
        drop(receipt.persist(stage.join(MARKER)).map_err(failed)?);
        publish(&stage, destination).map_err(failed)?;
        drop(databases);
        Ok(())
    })();
    if result.is_err() {
        if let Err(cause) = fs::remove_dir_all(&stage) {
            tracing::debug!(event = "state_migration_staging_retained", kind = ?cause.kind(), "下次迁移时清除未提交暂存");
        }
    }
    drop(legacy_lock);
    result
}

fn sync_marker(path: &Path, record: &str) -> Result<(), String> {
    let mut file = File::create(path).map_err(failed)?;
    file.write_all(record.as_bytes()).map_err(failed)?;
    file.sync_all().map_err(failed)
}

fn copy(source: &Path, target: &Path) -> Result<(), String> {
    if !metadata(source)?.is_some_and(|meta| meta.is_file()) {
        return Err(failed("关联文件不是普通文件"));
    }
    let mut reader = File::open(source).map_err(failed)?;
    let before = reader.metadata().map_err(failed)?;
    let mut writer = File::create(target).map_err(failed)?;
    let bytes = io::copy(&mut reader, &mut writer).map_err(failed)?;
    let after = fs::metadata(source).map_err(failed)?;
    if bytes != before.len() || bytes != after.len() || before.modified().map_err(failed)? != after.modified().map_err(failed)? {
        return Err(failed("迁移时原关联文件仍在更改"));
    }
    writer.sync_all().map_err(failed)
}

fn snapshot(source: &Path, target: &Path, group: Group, name: &str) -> Result<Connection, String> {
    let open = |flags| Connection::open_with_flags(source, flags).map_err(failed);
    if !metadata(source)?.is_some_and(|meta| meta.is_file()) {
        return Err(failed("原数据库不是普通文件"));
    }
    let writer = open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    writer.busy_timeout(Duration::ZERO).map_err(failed)?;
    // Separate read connection: backup covers WAL, and the held reservation excludes legacy writes.
    writer.execute_batch("BEGIN IMMEDIATE").map_err(failed)?;
    let reader = open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    validate_schema(&reader, group, name)?;
    let mut copy = Connection::open(target).map_err(failed)?;
    if !matches!(Backup::new(&reader, &mut copy).map_err(failed)?.step(-1).map_err(failed)?, StepResult::Done) {
        return Err(failed("无法完成一致性数据库快照"));
    }
    verify(&reader, &copy)?;
    drop(copy);
    OpenOptions::new().write(true).open(target).and_then(|file| file.sync_all()).map_err(failed)?;
    Ok(writer)
}

fn validate_schema(db: &Connection, group: Group, name: &str) -> Result<(), String> {
    let tables: &[&str] = match group {
        Group::Config => &["app_settings"],
        Group::ScheduledTasks => &["tasks", "runs"],
        Group::Meeting => &["meeting_state"],
        Group::CodeAgentSharing if name == "codeagent-sharing.sqlite3" => &["settings"],
        Group::CodeAgentSharing if name == "sharing-pending.sqlite3" => &["pending"],
        Group::CodeAgentSharing => &[],
        Group::FileTasks => &["metadata"],
        _ => unreachable!("only SQLite members are supplied"),
    };
    if tables.is_empty() {
        // Either legacy layout can be the first user of the shared ledger database.
        if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name IN ('metadata', 'allowed_accounts'))", [], |row| row.get::<_, bool>(0)).map_err(failed)? {
            return Err(failed("无法识别旧共享额度数据库"));
        }
    } else {
        for table in tables {
            if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)", [table], |row| row.get::<_, bool>(0)).map_err(failed)? {
                return Err(failed("旧数据库缺少已知业务表，未创建空库"));
            }
        }
    }
    Ok(())
}

fn verify(source: &Connection, snapshot: &Connection) -> Result<(), String> {
    let check: String = snapshot.query_row("PRAGMA quick_check", [], |row| row.get(0)).map_err(failed)?;
    if check != "ok" {
        return Err(failed("SQLite 快照校验失败"));
    }
    let mut tables = source.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name").map_err(failed)?;
    let mut rows = tables.query([]).map_err(failed)?;
    let mut any_table = false;
    // 快照保留原库结构、主键和迁移所需的旧字段；逐表确认记录数量。
    while let Some(row) = rows.next().map_err(failed)? {
        any_table = true;
        let table: String = row.get(0).map_err(failed)?;
        let query = format!("SELECT count(*) FROM \"{}\"", table.replace('"', "\"\""));
        let count = |db: &Connection| db.query_row(&query, [], |row| row.get::<_, i64>(0)).map_err(failed);
        if count(source)? != count(snapshot)? {
            return Err(failed("数据库快照记录数不一致"));
        }
    }
    if !any_table {
        return Err(failed("旧 SQLite 库没有可确认的业务表"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
