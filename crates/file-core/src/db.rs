use crate::{
    config::Config,
    convert,
    model::{Action, FileRecord, Snapshot, Summary},
};
use anyhow::Result;
use rusqlite::{params, Connection, Params, Row};
use serde::{de::DeserializeOwned, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub const SCHEMA: &str = include_str!("schema.sql");
/// 当前任务库 schema 版本；不兼容的既有库一律拒绝，按 R-04 重新分析，不做迁移。
/// 5 起归类改为「大类」一级结构；6 起文件名称与目标占用键采用 Windows 序数
/// 忽略大小写语义，不能复用旧 Unicode 小写键生成的计划；7 移除不参与冲突决策的
/// 目标预留与保留者表；8 保留可重算计划的扫描污点，并允许未知修改时间。
/// 旧任务按统一版本边界重新分析，不修改旧任务库。
pub const SCHEMA_VERSION: i64 = 8;
pub struct Database {
    pub conn: Connection,
    pub directory: PathBuf,
}

/// P-10：任务库边界记录结果及 SQLite/I/O 类别，不记录 SQL 参数和正文。
fn observe<T>(operation: &'static str, body: impl FnOnce() -> Result<T>) -> Result<T> {
    let span = jchtools_foundation::logging::operation_span("task_database", operation);
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::debug!(
        component = "task_database",
        event = "database_operation_started",
        "任务数据库操作开始"
    );
    let result = body();
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(_) => tracing::debug!(
            component = "task_database",
            event = "database_operation_completed",
            elapsed_ms,
            "任务数据库操作完成"
        ),
        Err(error) => {
            let sqlite = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code);
            let io = error.downcast_ref::<std::io::Error>();
            let error_type = if error.downcast_ref::<rusqlite::Error>().is_some() {
                "sqlite"
            } else if io.is_some() {
                "io"
            } else {
                "other"
            };
            tracing::error!(component = "task_database", event = "database_operation_failed", stage = operation, error_type, sqlite_code = ?sqlite, io_kind = ?io.map(std::io::Error::kind), error_code = ?io.and_then(std::io::Error::raw_os_error), elapsed_ms, "任务数据库操作失败");
        }
    }
    result
}

// 已发给用户、仍可能被再次打开的旧任务路径映射到已提交任务库。
// 外部或显式隔离目录不属于实际状态根，永远按原路径打开。
fn selected_directory(
    directory: &Path,
    app_state: impl FnOnce() -> std::result::Result<PathBuf, String>,
) -> Result<Cow<'_, Path>> {
    use jchtools_foundation::app_paths::{group_dir, Group};
    let root = directory.parent()
        .filter(|path| path.ends_with("tasks"))
        .and_then(Path::parent)
        .filter(|root| root.is_absolute());
    if let (Some(root), Some(name)) = (root, directory.file_name()) {
        if app_state().is_ok_and(|state| same_state_root(&state, root)) {
            let selected = group_dir(root, Group::FileTasks).map_err(anyhow::Error::msg)?;
            if selected != root {
                return Ok(Cow::Owned(selected.join("tasks").join(name)));
            }
        }
    }
    Ok(Cow::Borrowed(directory))
}

fn same_state_root(expected: &Path, actual: &Path) -> bool {
    #[cfg(windows)]
    if let (Some(expected), Some(actual)) = (expected.to_str(), actual.to_str()) {
        return expected.eq_ignore_ascii_case(actual.strip_prefix(r"\\?\").unwrap_or(actual));
    }
    expected == actual
}

impl Database {
    pub fn create(directory: &Path) -> Result<Self> {
        observe("create", || Self::create_inner(directory))
    }

    fn create_inner(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let mut value = Self::open(directory)?;
        // 建表与索引只提交一次，避免新任务为每条 DDL 单独提交。
        let transaction = value.conn.transaction()?;
        transaction.execute_batch(SCHEMA)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(value)
    }
    pub fn open(directory: &Path) -> Result<Self> {
        Self::open_impl(directory, false)
    }
    /// 只读/打开已有任务库的场景使用：库文件不存在时报错，不静默创建空库。
    pub fn open_existing(directory: &Path) -> Result<Self> {
        Self::open_impl(directory, true)
    }
    fn open_impl(directory: &Path, existing_only: bool) -> Result<Self> {
        observe("open", || Self::open_unlogged(directory, existing_only))
    }

    fn open_unlogged(directory: &Path, existing_only: bool) -> Result<Self> {
        let selected = selected_directory(directory, jchtools_foundation::app_paths::state_dir_unlogged)?;
        let path = selected.join("task.sqlite3");
        let existed = path.is_file();
        if existing_only || selected.as_ref() != directory {
            anyhow::ensure!(existed, "任务库文件不存在：{}", path.display());
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=FILE; PRAGMA cache_size=-65536; PRAGMA foreign_keys=ON;")?;
        // 新建库版本为 0，建库事务随后写入当前版本；所有既有库（包括普通打开和
        // create 的入口）都必须拒绝不兼容版本，不能执行旧计划或将其重标为当前版本。
        if existed {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            anyhow::ensure!(
                version == SCHEMA_VERSION,
                "任务库版本不兼容（{version} ≠ {SCHEMA_VERSION}）：旧任务由历史版本生成，请重新分析后再执行"
            );
        }
        Ok(Self {
            conn,
            directory: selected.into_owned(),
        })
    }
    pub fn set<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.conn.execute("INSERT INTO metadata(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, serde_json::to_string(value)?])?;
        Ok(())
    }
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        let value: String =
            self.conn
                .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| {
                    r.get(0)
                })?;
        Ok(serde_json::from_str(&value)?)
    }
    // 配置可能来自旧版本任务库，需剥除已删除的设置键后再反序列化；
    // metadata 里存的是原始 JSON 文本，不能经 get<T> 先反序列化成字符串。
    pub fn config(&self) -> Result<Config> {
        let raw: String =
            self.conn
                .query_row("SELECT value FROM metadata WHERE key=?1", ["config"], |r| {
                    r.get(0)
                })?;
        Config::from_json_text(&raw)
    }
    pub fn summary(&self) -> Result<Summary> {
        self.get("summary")
    }
    pub fn log(
        &self,
        phase: &str,
        source: &str,
        target: &str,
        result: &str,
        reason: &str,
        size: u64,
    ) -> Result<()> {
        // 执行阶段每动作两条日志（数万动作），必须命中语句缓存：conn.execute 每次重新
        // 解析 SQL，批量语句缓存在大任务上是秒级差异。
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO events(time,phase,source,target,result,reason,size) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?;
        stmt.execute(params![
            chrono::Utc::now().to_rfc3339(),
            phase,
            source,
            target,
            result,
            reason,
            i64::try_from(size)?
        ])?;
        Ok(())
    }
    /// `name` 传分析时的原文件名；`name` 列的序数比较键与 name16/rel16（C-03 平局规则
    /// 用的 UTF-16 单元数）在此统一计算，调用方不再各自预折叠。
    pub fn insert_file(
        &self,
        rel: &str,
        name: &str,
        normal: &str,
        snapshot: &Snapshot,
    ) -> Result<()> {
        let folded = crate::fsutil::fold_rel(name);
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO files(rel,name,normal,size,mtime,created,name16,rel16,identity,links) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?;
        stmt.execute(params![
            rel,
            folded,
            normal,
            i64::try_from(snapshot.size)?,
            snapshot.modified_ns,
            snapshot.created_ns,
            i64::try_from(name.encode_utf16().count())?,
            i64::try_from(rel.encode_utf16().count())?,
            snapshot.identity,
            i64::try_from(snapshot.links)?
        ])?;
        Ok(())
    }
    /// 扫描登记目录行。name 由调用方小写后传入，仅供目录名称匹配。
    pub fn insert_dir(&self, rel: &str, name: &str, depth: i64) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("INSERT INTO directories(rel,name,depth) VALUES(?1,?2,?3)")?;
        stmt.execute(params![rel, name, depth])?;
        Ok(())
    }
    /// 哈希回写（候选分页循环逐条到达，走语句缓存）。
    pub fn set_file_hash(&self, id: i64, hash: &str) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE files SET hash=?1 WHERE id=?2")?;
        stmt.execute(params![hash, id])?;
        Ok(())
    }
    pub fn deactivate_file_id(&self, id: i64) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE files SET active=0 WHERE id=?1")?;
        stmt.execute(params![id])?;
        Ok(())
    }
    pub fn deactivate_file_rel(&self, rel: &str) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE files SET active=0 WHERE rel=?1")?;
        stmt.execute(params![rel])?;
        Ok(())
    }
    /// 记录扫描污点：该目录里存在盘上可见但未入盘点的内容（被过滤/读取失败），
    /// 空目录规划据此（并向上传播）拒绝把它当作空目录。
    pub fn remember_taint(&self, rel: &str) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO scan_taint(rel) VALUES(?1)")?;
        stmt.execute(params![rel])?;
        Ok(())
    }
    pub fn files<P: Params>(&self, sql: &str, args: P) -> Result<Vec<FileRecord>> {
        // prepare_cached：分页循环里同一 SQL 反复到达，避免每页重新解析。
        // 传入的 SQL 文本必须跨调用逐字稳定，否则缓存永远不命中（只是退回逐次解析）。
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(args, file_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
    /// 与 FILE_COLUMNS 同序的按 id 取行 SQL（写死列清单换静态常量，避免每次调用 format!）。
    const FILE_BY_ID_SQL: &str =
        "SELECT id,rel,name,normal,size,mtime,created,name16,rel16,identity,links,hash,cleanable FROM files WHERE id=?1";
    pub fn file(&self, id: i64) -> Result<FileRecord> {
        let mut stmt = self.conn.prepare_cached(Self::FILE_BY_ID_SQL)?;
        stmt.query_row([id], file_row).map_err(Into::into)
    }
    pub fn add_action(&self, action: &Action) -> Result<i64> {
        let mut stmt = self
            .conn
            .prepare_cached("INSERT INTO actions(kind,source,target,body,selected,state) VALUES(?1,?2,?3,?4,?5,'pending')")?;
        stmt.execute(params![
            serde_json::to_string(&action.kind)?,
            action.source,
            action.target,
            serde_json::to_string(action)?,
            action.selected
        ])?;
        Ok(self.conn.last_insert_rowid())
    }
    pub fn action(&self, id: i64) -> Result<Action> {
        self.conn
            .query_row(
                "SELECT id,body,selected,state FROM actions WHERE id=?1",
                [id],
                action_row,
            )
            .map_err(Into::into)
    }
    pub fn actions_page(&self, after: i64, limit: usize) -> Result<Vec<Action>> {
        self.actions_page_filtered(after, limit, None)
    }
    /// kind_filter: None=全部；"delete"/"move"/"empty_directory" 为动作类型，
    /// "git_project" 仅列出整体移动到集合的项目。
    /// kind 白名单外的取值视为调用错误，直接报错，避免拼接出意外 SQL 语义。
    pub fn actions_page_filtered(
        &self,
        after: i64,
        limit: usize,
        kind_filter: Option<&str>,
    ) -> Result<Vec<Action>> {
        let limit = convert::usize_as_i64(limit.min(1000));
        let rows = if kind_filter == Some("git_project") {
            // 整体项目移动没有普通文件快照，其目标是集合的直接子项。
            let collection = crate::task::GIT_COLLECTION_DIR;
            let direct_or_nested = format!("{collection}/?*");
            let nested = format!("{collection}/*/*");
            let mut statement = self.conn.prepare_cached(
                "SELECT id,body,selected,state FROM actions WHERE id>?1 AND kind=?2
                    AND target GLOB ?3 AND target NOT GLOB ?4
                    AND json_type(body, '$.expected') = 'null'
                    ORDER BY id LIMIT ?5",
            )?;
            let rows = statement
                .query_map(params![after, "\"move\"", direct_or_nested, nested, limit], action_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        } else if let Some(kind) = kind_filter {
            anyhow::ensure!(
                matches!(kind, "delete" | "move" | "empty_directory"),
                "未知的行动类型筛选：{kind}"
            );
            let like = format!("\"{kind}\"");
            let mut statement = self.conn.prepare_cached("SELECT id,body,selected,state FROM actions WHERE id>?1 AND kind=?2 ORDER BY id LIMIT ?3")?;
            let rows = statement
                .query_map(params![after, like, limit], action_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        } else {
            let mut statement = self.conn.prepare_cached(
                "SELECT id,body,selected,state FROM actions WHERE id>?1 ORDER BY id LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![after, limit], action_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        Ok(rows)
    }
    /// 仅记录用户亲自重新勾选、尚未满足依赖的请求。初始默认勾选不属于用户请求。
    pub fn requested_selections(&self) -> Result<std::collections::HashSet<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT CAST(value AS INTEGER) FROM metadata WHERE key GLOB 'selection_request:*'",
        )?;
        let ids = stmt.query_map([], |row| row.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_selection_request(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM metadata WHERE key=?1",
            [format!("selection_request:{id}")],
        )?;
        Ok(())
    }

    pub fn set_selected(&self, id: i64, selected: bool) -> Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        let status: String = self.get("status")?;
        anyhow::ensure!(status == "ready", "只能修改待确认的整理计划");
        let changed = transaction.execute(
            "UPDATE actions SET selected=?1 WHERE id=?2 AND state='pending' \
             AND kind <> '\"empty_directory\"' \
             AND EXISTS(SELECT 1 FROM metadata WHERE key='status' AND value=?3)",
            params![selected, id, serde_json::to_string("ready")?],
        )?;
        anyhow::ensure!(changed == 1, "计划已开始执行或该项不存在，选择未改变");
        if selected {
            self.set(&format!("selection_request:{id}"), &id)?;
        } else {
            self.clear_selection_request(id)?;
        }
        transaction.commit()?;
        Ok(())
    }
    pub fn mark_action(&self, id: i64, state: &str) -> Result<()> {
        // 状态白名单：与 engine.rs 实际使用的状态集合保持一致。
        anyhow::ensure!(
            matches!(
                state,
                "pending" | "done" | "skipped" | "failed" | "unselected"
            ),
            "非法的行动状态：{state}"
        );
        let mut stmt = self
            .conn
            .prepare_cached("UPDATE actions SET state=?1 WHERE id=?2")?;
        let changed = stmt.execute(params![state, id])?;
        anyhow::ensure!(changed == 1, "行动不存在或状态未改变");
        Ok(())
    }
}
pub const FILE_COLUMNS: &str =
    "id,rel,name,normal,size,mtime,created,name16,rel16,identity,links,hash,cleanable";
/// 同一列清单的别名限定形式，供与其他表 JOIN 的查询使用（未限定的 `id` 会歧义）。
/// 由 FILE_COLUMNS 派生，避免两份清单各自漂移。
pub fn file_columns_qualified(alias: &str) -> String {
    FILE_COLUMNS
        .split(',')
        .map(|column| format!("{alias}.{column}"))
        .collect::<Vec<_>>()
        .join(",")
}
/// SQLite 以有符号 i64 存 size/links；写入方恒非负，读回负值即库损坏，按错误上报。
fn nonneg_u64(row: &Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    u64::try_from(row.get::<_, i64>(idx)?).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Integer,
            "库中存在负的文件大小/链接数".into(),
        )
    })
}
fn file_row(row: &Row<'_>) -> rusqlite::Result<FileRecord> {
    file_row_offset(row, 0)
}
/// 与 FILE_COLUMNS 同序的行解析，从第 `offset` 列起读（供前面带有附加列的 JOIN 使用）。
fn file_row_offset(row: &Row<'_>, offset: usize) -> rusqlite::Result<FileRecord> {
    let column = |i: usize| i + offset;
    Ok(FileRecord {
        id: row.get(column(0))?,
        rel: row.get(column(1))?,
        name: row.get(column(2))?,
        normalized: row.get(column(3))?,
        snapshot: Snapshot {
            size: nonneg_u64(row, column(4))?,
            modified_ns: row.get(column(5))?,
            created_ns: row.get(column(6))?,
            identity: row.get(column(9))?,
            links: nonneg_u64(row, column(10))?,
        },
        hash: row.get(column(11))?,
        cleanable: row.get(column(12))?,
    })
}
fn action_row(row: &Row<'_>) -> rusqlite::Result<Action> {
    let json: String = row.get(1)?;
    let mut action: Action = serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    action.id = row.get(0)?;
    action.selected = row.get(2)?;
    action.state = row.get(3)?;
    Ok(action)
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests {
    use super::{Database, SCHEMA_VERSION};

    #[test]
    fn old_task_location_uses_current_plan_without_reopening_legacy_record_for_write() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("user-state");
        let old = state.join("tasks/plan-1");
        let original = Database::create(&old)?;
        original.set("status", &"ready")?;
        let selected = super::selected_directory(&old, || Ok(state.clone()))?;
        assert_ne!(selected.as_ref(), old);
        let moved = Database::open_existing(&selected)?;
        moved.set("status", &"done")?;
        let reopened = super::selected_directory(&old, || Ok(state.clone()))?;
        assert_eq!(Database::open_existing(&reopened)?.get::<String>("status")?, "done");
        assert_eq!(original.get::<String>("status")?, "ready");
        assert_eq!(super::selected_directory(&old, || Ok(temp.path().join("another-state")))?.as_ref(), old);
        Ok(())
    }

    #[test]
    fn action_pages_filter_before_limiting_and_preserve_decisions() -> anyhow::Result<()> {
        use crate::model::{Action, ActionKind};

        let temp = tempfile::tempdir()?;
        let db = Database::create(temp.path())?;
        db.set("status", &"ready")?;
        let add = |kind, source: &str| db.add_action(&Action {
            kind,
            source: source.to_owned(),
            ..Action::default()
        });
        let first = add(ActionKind::Delete, "a")?;
        let moved = add(ActionKind::Move, "b")?;
        let last = add(ActionKind::Delete, "c")?;
        let page = db.actions_page_filtered(first, 1, Some("delete"))?;
        assert_eq!(page.iter().map(|a| a.id).collect::<Vec<_>>(), [last]);
        assert_eq!(db.actions_page(first, 1)?[0].id, moved);
        assert!(db.actions_page_filtered(0, 1, Some("unknown")).is_err());
        assert!(db.actions_page(last, 1)?.is_empty());
        db.set_selected(first, false)?;
        db.mark_action(first, "unselected")?;
        assert!(db.set_selected(first, true).is_err());
        assert!(db.mark_action(first, "unknown").is_err());
        let action = db.action(first)?;
        assert!(!action.selected);
        assert_eq!(action.state, "unselected");
        db.set("status", &"executing")?;
        assert!(db.set_selected(last, false).is_err());
        assert!(db.action(last)?.selected);
        Ok(())
    }

    #[test]
    fn git_project_filter_pages_only_whole_project_moves() -> anyhow::Result<()> {
        use crate::model::{Action, ActionKind, Snapshot};

        let temp = tempfile::tempdir()?;
        let db = Database::create(temp.path())?;
        let add = |kind, source: &str, target: &str, expected| db.add_action(&Action {
            kind,
            source: source.into(),
            target: Some(target.into()),
            expected,
            ..Action::default()
        });

        let first = add(ActionKind::Move, "old/one", "Git项目集合/one", None)?;
        add(ActionKind::Move, "old/report.txt", "Git项目集合/report.txt", Some(Snapshot {
            size: 1, modified_ns: Some(1), created_ns: None, identity: "report".into(), links: 1,
        }))?;
        add(ActionKind::Move, "other/file.txt", "文档/file.txt", None)?;
        add(ActionKind::Move, "other/folder", "Git项目集合/nested/folder", None)?;
        let second = add(ActionKind::Move, "old/two", "Git项目集合/two", None)?;

        let page = db.actions_page_filtered(first, 1, Some("git_project"))?;
        assert_eq!(page.iter().map(|action| action.id).collect::<Vec<_>>(), [second]);
        assert!(db.actions_page_filtered(second, 1, Some("git_project"))?.is_empty());
        Ok(())
    }

    #[test]
    fn reopened_plan_keeps_scan_boundaries_and_required_cleanup() -> anyhow::Result<()> {
        use crate::model::{Action, ActionKind};
        let directory = tempfile::tempdir()?;
        let db = Database::create(directory.path())?;
        db.set("status", &"ready")?;
        db.remember_taint("excluded_dir")?;
        let cleanup = db.add_action(&Action {
            kind: ActionKind::EmptyDirectory,
            source: "empty".into(),
            ..Action::default()
        })?;
        let delete = db.add_action(&Action {
            source: "file.txt".into(),
            ..Action::default()
        })?;
        drop(db);

        let db = Database::open_existing(directory.path())?;
        let boundary: String = db.conn.query_row("SELECT rel FROM scan_taint", [], |row| row.get(0))?;
        assert_eq!(boundary, "excluded_dir");
        assert!(db.set_selected(cleanup, false).is_err());
        assert!(db.action(cleanup)?.selected);
        db.set_selected(delete, false)?;
        assert!(!db.action(delete)?.selected);
        Ok(())
    }

    // 覆盖 R-04、C-10：既有旧计划不能被普通打开或重新建库绕过版本拒绝。
    #[test]
    fn existing_database_version_is_checked() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        for version in [0, SCHEMA_VERSION - 1, SCHEMA_VERSION + 1] {
            let directory = temp.path().join(version.to_string());
            let db = Database::create(&directory)?;
            db.conn.pragma_update(None, "user_version", version)?;
            drop(db);

            assert!(
                Database::open_existing(&directory).is_err(),
                "打开既有库必须拒绝不兼容版本 {version}"
            );
            assert!(
                Database::open(&directory).is_err(),
                "普通打开不能绕过不兼容版本 {version}"
            );
            assert!(
                Database::create(&directory).is_err(),
                "重新建库不能把不兼容版本 {version} 标为当前版本"
            );
            let conn = rusqlite::Connection::open(directory.join("task.sqlite3"))?;
            let actual: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            assert_eq!(actual, version, "拒绝时保留原库版本");
        }
        Ok(())
    }

    #[test]
    fn actions_are_paged_in_order_and_invalid_saved_rows_are_rejected() {
        use crate::model::{Action, ActionKind};
        let directory = tempfile::tempdir().unwrap();
        let db = Database::create(directory.path()).unwrap();
        let delete = db.add_action(&Action {
            kind: ActionKind::Delete,
            source: "delete.txt".into(),
            ..Action::default()
        }).unwrap();
        let moved = db.add_action(&Action {
            kind: ActionKind::Move,
            source: "file.txt".into(),
            target: Some("document/file.txt".into()),
            ..Action::default()
        }).unwrap();
        let next = db.add_action(&Action {
            kind: ActionKind::Delete,
            source: "other.txt".into(),
            ..Action::default()
        }).unwrap();
        assert_eq!(db.actions_page(delete, 1).unwrap()[0].id, moved);
        let filtered = db.actions_page_filtered(delete, 100, Some("delete")).unwrap();
        assert_eq!(filtered.iter().map(|row| row.id).collect::<Vec<_>>(), [next]);
        assert!(db.actions_page_filtered(0, 10, Some("unexpected")).is_err());
        db.conn.execute("UPDATE actions SET body='{' WHERE id=?1", [moved]).unwrap();
        let err = db.actions_page_filtered(delete, 100, Some("move")).unwrap_err();
        assert!(matches!(err.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::FromSqlConversionFailure(..))));
        assert_eq!(db.action(next).unwrap().source, "other.txt");
    }

    #[test]
    fn file_sizes_keep_full_precision_and_corrupt_negative_links_do_not_wrap() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::create(directory.path()).unwrap();
        let snapshot = crate::model::Snapshot {
            size: 12u64 << 40,
            modified_ns: Some(1),
            created_ns: None,
            identity: "identity".into(),
            links: 1,
        };
        db.insert_file("big.bin", "big.bin", "big.bin", &snapshot).unwrap();
        assert_eq!(db.file(1).unwrap().snapshot, snapshot);
        let no_mtime = crate::model::Snapshot { modified_ns: None, ..snapshot };
        db.insert_file("unknown.bin", "unknown.bin", "unknown.bin", &no_mtime).unwrap();
        assert_eq!(db.file(2).unwrap().snapshot, no_mtime);
        db.conn.execute("UPDATE files SET links=-1", []).unwrap();
        let err = db.file(1).unwrap_err();
        assert!(err.to_string().contains("负的文件大小/链接数"), "{err:#}");
    }

    // 覆盖 C-02、附录 B、S-01：名称键与目标预留均使用 Windows 序数忽略大小写。
    #[test]
    fn windows_ordinal_database_keys() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::create(temp.path())?;
        let snapshot = crate::model::Snapshot {
            size: 1,
            modified_ns: Some(0),
            created_ns: None,
            identity: String::new(),
            links: 1,
        };
        for (rel, name) in [
            ("a/Σ.txt", "Σ.txt"),
            ("b/ς.txt", "ς.txt"),
            ("a/İ.txt", "İ.txt"),
            ("b/i\u{0307}.txt", "i\u{0307}.txt"),
        ] {
            db.insert_file(rel, name, "", &snapshot)?;
        }
        assert_eq!(db.file(1)?.name, db.file(2)?.name, "Σ 与 ς 是序数同名");
        assert_ne!(
            db.file(3)?.name,
            db.file(4)?.name,
            "İ 与 i 加组合点不是序数同名"
        );
        Ok(())
    }
}
