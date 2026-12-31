use crate::{IntervalUnit, RunLog, RunRecord, Snapshot, Task, TaskStatus};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, String>;

pub(crate) fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

/// 状态根目录：生产使用 foundation 的用户状态目录；本包 UT 以进程级
/// `JCHTOOLS_TEST_STATE_DIR` 绝对路径覆盖（见 TestStateRoot），不读写真实状态。
#[cfg(not(test))]
pub(crate) fn state_dir() -> Result<PathBuf> {
    jchtools_foundation::app_paths::state_dir()
}

#[cfg(test)]
pub(crate) fn state_dir() -> Result<PathBuf> {
    let path = std::env::var_os("JCHTOOLS_TEST_STATE_DIR").ok_or("定时任务 UT 未设置隔离目录")?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err("定时任务 UT 隔离目录必须为绝对路径".into());
    }
    Ok(path)
}

#[cfg(test)]
static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// UT 隔离根：持有进程锁并发布测试状态目录，析构时清除。同一进程内的
/// 数据库测试由此串行，避免环境变量互相干扰；工作线程仍可读取该目录。
#[cfg(test)]
pub(crate) struct TestStateRoot {
    _guard: std::sync::MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
}

#[cfg(test)]
impl TestStateRoot {
    pub(crate) fn new() -> Self {
        let guard = TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().expect("创建测试状态目录");
        std::env::set_var("JCHTOOLS_TEST_STATE_DIR", dir.path());
        Self { _guard: guard, dir }
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        self.dir.path()
    }
}

#[cfg(test)]
impl Drop for TestStateRoot {
    fn drop(&mut self) {
        std::env::remove_var("JCHTOOLS_TEST_STATE_DIR");
    }
}

fn period(task: &Task) -> Result<i64> {
    let unit = match task.unit {
        IntervalUnit::Minutes => 1,
        IntervalUnit::Hours => 60,
    };
    task.interval
        .checked_mul(unit)
        .and_then(|v| v.checked_mul(60_000))
        .and_then(|v| i64::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| "执行周期必须为有效的正整数".into())
}

pub(crate) fn data_dir() -> Result<PathBuf> {
    use jchtools_foundation::app_paths::{group_dir, Group};
    group_dir(&state_dir()?, Group::ScheduledTasks)
}

pub(crate) fn open() -> Result<Connection> {
    open_with_timeout(Duration::from_secs(5))
}

// 调度与 Job 状态使用同一轮询；锁被其他连接占用时让出本轮，不能长时间停住计时与取消。
pub(crate) fn open_poll() -> Result<Connection> {
    open_with_timeout(Duration::from_millis(25))
}

fn open_with_timeout(timeout: Duration) -> Result<Connection> {
    let root = data_dir()?;
    std::fs::create_dir_all(&root).map_err(|_| "无法创建定时任务状态目录")?;
    let db = Connection::open(root.join("scheduled-tasks.sqlite3"))
        .map_err(|_| "无法打开定时任务数据库")?;
    let deadline = Instant::now() + timeout;
    loop {
        db.busy_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "无法设置定时任务数据库等待时间")?;
        let Err(error) = db
            .execute_batch(include_str!("schema.sql"))
            .and_then(|()| retire_legacy_refresh(&db))
            .and_then(|()| migrate_log_flags(&db))
        else {
            break;
        };
        // 切换 WAL 时锁升级可能立即报忙，不一定经过 SQLite 的 busy handler。
        // 初始化语句可重入；只重试短时争用，沿用各入口原有的等待上限。
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || error.sqlite_error_code() != Some(ErrorCode::DatabaseBusy) {
            tracing::debug!(error = %error, "无法初始化定时任务数据库");
            return Err("无法初始化定时任务数据库".into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    // 初始化等待不消耗后续事务各自的等待预算。
    db.busy_timeout(timeout)
        .map_err(|_| "无法设置定时任务数据库等待时间")?;
    Ok(db)
}

fn has_legacy_refresh(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='codeagent_refresh')",
        [],
        |row| row.get(0),
    )
}

fn retire_legacy_refresh(db: &Connection) -> rusqlite::Result<()> {
    if !has_legacy_refresh(db)? {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    // 另一个进程可能已经在我们等待写锁时完成迁移。
    if !has_legacy_refresh(&tx)? {
        return tx.commit();
    }
    // 只有旧版本实际登记为内置且仍使用原固定命令的任务才退役。
    let retired: Option<i64> = tx
        .query_row(
            "SELECT t.id FROM codeagent_refresh c JOIN tasks t ON t.id=c.task_id
             WHERE c.singleton=1 AND CASE WHEN json_valid(t.config)
                 THEN json_extract(t.config,'$.command')='codeagent -p hello' ELSE 0 END",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let mut logs = Vec::new();
    if let Some(id) = retired {
        let mut stmt = tx.prepare("SELECT id FROM runs WHERE task_id=?1")?;
        logs = stmt
            .query_map([id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("DELETE FROM tasks WHERE id=?1", [id])?;
    }
    tx.execute_batch("DROP TABLE codeagent_refresh")?;
    tx.commit()?;
    for run_id in logs {
        if remove_log(run_id).is_err() {
            tracing::warn!(
                event = "scheduled_log_cleanup_failed",
                run_id,
                stage = "retire",
                "清理旧内置任务日志失败"
            );
        }
    }
    Ok(())
}

fn decode(row: &rusqlite::Row<'_>, column: usize, id: i64, enabled: bool) -> Result<Task> {
    let config = row
        .get_ref(column)
        .map_err(|_| "定时任务配置损坏")?
        .as_str()
        .map_err(|_| "定时任务配置损坏")?;
    let mut task: Task = serde_json::from_str(config).map_err(|_| "定时任务配置损坏")?;
    task.id = id;
    task.enabled = enabled;
    validate(&task)?;
    Ok(task)
}

fn quarantine(db: &Connection, id: i64, reason: &str) -> Result<()> {
    db.execute("UPDATE tasks SET next_run=NULL,manual=0 WHERE id=?1", [id])
        .map_err(|_| "无法隔离损坏的任务")?;
    tracing::warn!(
        event = "scheduled_task_quarantined",
        task_id = id,
        reason,
        "配置异常，取消本任务的计划和待执行请求，保留原配置及历史"
    );
    Ok(())
}

// 只在保存时校验；旧任务按原环境运行，不能因新增限制而停止调度。
pub fn validate_environment_names(
    environment: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let mut names = std::collections::HashSet::with_capacity(environment.len());
    for name in environment.keys() {
        if !names.insert(name.to_uppercase()) {
            return Err("环境变量名称不能重复（不区分大小写）".into());
        }
    }
    Ok(())
}

fn validate(task: &Task) -> Result<()> {
    if task.name.trim().is_empty() {
        return Err("任务名称不能为空".into());
    }
    if task.command.trim().is_empty() {
        return Err("执行命令不能为空".into());
    }
    period(task)?;
    if !task.shell.eq_ignore_ascii_case("cmd.exe")
        && !task.shell.eq_ignore_ascii_case("powershell.exe")
    {
        return Err("请选择 cmd.exe 或 powershell.exe".into());
    }
    if task.timeout_seconds == Some(0)
        || task
            .timeout_seconds
            .is_some_and(|v| v > i64::MAX.cast_unsigned())
    {
        return Err("超时时间必须为有效的正整数秒".into());
    }
    if task
        .environment
        .keys()
        .any(|key| key.is_empty() || key.contains('=') || key.contains('\0'))
        || task.environment.values().any(|value| value.contains('\0'))
    {
        return Err("环境变量名称或值无效".into());
    }
    Ok(())
}

pub(crate) fn save(task: &Task) -> Result<i64> {
    save_edit(task, true)
}

pub(crate) fn save_edit(task: &Task, update_enabled: bool) -> Result<i64> {
    validate(task)?;
    validate_environment_names(&task.environment)?;
    let mut db = open()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法保存定时任务")?;
    let config = serde_json::to_string(task).map_err(|_| "无法编码定时任务配置")?;
    let id = if task.id == 0 {
        let next = if task.enabled {
            Some(now().saturating_add(period(task)?))
        } else {
            None
        };
        tx.execute(
            "INSERT INTO tasks(id,config,enabled,next_run)
             SELECT max(coalesce((SELECT max(id) FROM tasks),0),
                        coalesce((SELECT highest FROM deleted_task_id WHERE singleton=1),0))+1,
                    ?1,?2,?3",
            params![config, task.enabled, next],
        )
        .map_err(|_| "无法新增定时任务")?;
        tx.last_insert_rowid()
    } else {
        let (old, old_next) = stored_task(&tx, task.id)?;
        let enabled = old.enabled;
        let new_enabled = if update_enabled { task.enabled } else { enabled };
        let next = if new_enabled {
            if enabled {
                old_next.or(Some(now().saturating_add(period(task)?)))
            } else {
                Some(now().saturating_add(period(task)?))
            }
        } else {
            None
        };
        tx.execute(
            "UPDATE tasks SET config=?1,enabled=?2,next_run=?3 WHERE id=?4",
            params![config, new_enabled, next, task.id],
        )
        .map_err(|_| "无法保存定时任务")?;
        task.id
    };
    tx.commit().map_err(|_| "无法提交定时任务配置")?;
    Ok(id)
}

fn stored_task(db: &Connection, id: i64) -> Result<(Task, Option<i64>)> {
    let (task, next) = db
        .query_row(
            "SELECT config,enabled,next_run,valid_schedule FROM checked_tasks WHERE id=?1",
            [id],
            |row| {
                if !row.get::<_, bool>(3)? {
                    return Ok((Err("定时任务执行计划损坏".into()), None));
                }
                Ok((decode(row, 0, id, row.get(1)?), row.get(2)?))
            },
        )
        .optional()
        .map_err(|_| "无法读取定时任务")?
        .ok_or("定时任务不存在")?;
    Ok((task?, next))
}

pub(crate) fn set_enabled(id: i64, enabled: bool) -> Result<()> {
    let mut db = open()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法更新任务启用状态")?;
    let next = if enabled {
        let (task, next) = stored_task(&tx, id)?;
        if task.enabled { next } else { Some(now().saturating_add(period(&task)?)) }
    } else {
        None
    };
    let changed = tx.execute(
        "UPDATE tasks SET enabled=?1,next_run=?2 WHERE id=?3",
        params![enabled, next, id],
    )
    .map_err(|_| "无法更新任务启用状态")?;
    if changed == 0 {
        return Err("定时任务不存在".into());
    }
    tx.commit().map_err(|_| "无法提交任务启用状态".into())
}

pub(crate) fn delete(id: i64) -> Result<()> {
    let mut db = open()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法删除定时任务")?;
    let running: Option<Option<i64>> = tx
        .query_row("SELECT active_run FROM checked_tasks WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(|_| "无法读取定时任务")?;
    if running.ok_or("定时任务不存在")?.is_some() {
        return Err("任务正在运行，请先停止本次执行".into());
    }
    let run_ids = {
        let mut stmt = tx
            .prepare("SELECT id FROM runs WHERE task_id=?1")
            .map_err(|_| "无法读取执行记录")?;
        let rows = stmt
            .query_map([id], |row| row.get::<_, i64>(0))
            .map_err(|_| "无法读取执行记录")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| "无法读取执行记录")?
    };
    tx.execute("DELETE FROM tasks WHERE id=?1", [id])
        .map_err(|_| "无法删除定时任务")?;
    tx.commit().map_err(|_| "无法提交任务删除")?;
    let mut failed = false;
    for run_id in run_ids {
        if remove_log(run_id).is_err() {
            failed = true;
            tracing::warn!(
                event = "scheduled_log_cleanup_failed",
                task_id = id,
                run_id,
                stage = "delete",
                "删除任务日志失败"
            );
        }
    }
    if failed {
        return Err("任务已删除，但部分执行日志清理失败".into());
    }
    Ok(())
}

pub(crate) fn request_run(id: i64) -> Result<()> {
    let mut db = open()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法请求立即执行")?;
    stored_task(&tx, id)?;
    let changed = tx
        .execute(
            "UPDATE tasks SET manual=1 WHERE id=?1 AND running_run IS NULL AND manual=0",
            [id],
        )
        .map_err(|_| "无法请求立即执行")?;
    if changed == 0 {
        return Err("任务正在运行或等待执行".into());
    }
    tx.commit().map_err(|_| "无法请求立即执行".into())
}

pub(crate) fn request_stop(id: i64, run_id: i64) -> Result<()> {
    let db = open()?;
    let changed = db
        .execute(
            "UPDATE tasks SET stop=1 WHERE id=?1 AND (SELECT active_run FROM checked_tasks WHERE id=?1)=?2",
            params![id, run_id],
        )
        .map_err(|_| "无法请求停止任务")?;
    if changed == 0 {
        return Err("原执行已结束，请刷新后查看当前状态".into());
    }
    Ok(())
}

/// A connection reused for one visible observation session. Reopen on a failed list read.
pub struct Observer(Connection);

impl Observer {
    pub fn open() -> Result<Self> {
        open().map(Self)
    }

    pub fn list(&self) -> Result<Snapshot> {
        list(&self.0)
    }

    pub fn history(&self, id: i64) -> Result<Vec<RunRecord>> {
        history(&self.0, id)
    }

    pub fn read_log(&self, id: i64) -> Result<RunLog> {
        read_log(&self.0, id)
    }
}

fn list(db: &Connection) -> Result<Snapshot> {
    let (active, pid) = crate::service::status()?;
    let running = active && pid.is_some();
    let mut statement = db.prepare_cached(
        "SELECT t.id,t.config,t.enabled IS NOT 0,t.next_run,t.active_run,
                (SELECT status FROM runs r WHERE r.task_id=t.id AND r.status<>'运行中'
                 ORDER BY r.id DESC LIMIT 1),t.valid_schedule
         FROM checked_tasks t ORDER BY t.id",
    ).map_err(|_| "无法读取任务列表")?;
    let rows = statement
        .query_map([], |r| {
            let id = r.get::<_, i64>(0)?;
            let enabled = r.get::<_, bool>(2)?;
            let (config, next) = if r.get::<_, bool>(6)? {
                (decode(r, 1, id, enabled), r.get::<_, Option<i64>>(3)?)
            } else {
                (Err("定时任务执行计划损坏".into()), None)
            };
            Ok((
                id,
                config,
                enabled,
                next,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|_| "无法读取任务列表")?;
    let mut tasks = Vec::new();
    for row in rows {
        let (id, config, enabled, next_run, run, last) = row.map_err(|_| "无法读取任务列表")?;
        let running_run = run.filter(|_| running);
        let current_status = match (running, run) {
            _ if config.is_err() => "配置损坏",
            (true, Some(_)) => "运行中",
            (false, Some(_)) => "等待恢复",
            _ => "空闲",
        };
        let next_run = next_run.filter(|_| config.is_ok());
        let task = config.unwrap_or_else(|_| Task {
            id,
            name: format!("任务 #{id}（配置损坏）"),
            enabled,
            command: String::new(),
            working_directory: String::new(),
            interval: 0,
            unit: IntervalUnit::Minutes,
            shell: String::new(),
            environment: std::collections::BTreeMap::new(),
            timeout_seconds: None,
        });
        tasks.push(TaskStatus {
            task,
            running: running_run.is_some(),
            running_run,
            current_status: current_status.into(),
            last_result: last.unwrap_or_default(),
            next_run,
        });
    }
    Ok(Snapshot {
        running,
        pid,
        tasks,
    })
}

fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let duration: Option<i64> = row.get(4)?;
    Ok(RunRecord {
        id: row.get(0)?,
        task_id: row.get(1)?,
        started_at: row.get(2)?,
        ended_at: row.get(3)?,
        duration_ms: duration.and_then(|v| u64::try_from(v).ok()),
        trigger: row.get(5)?,
        status: row.get(6)?,
        exit_code: row.get(7)?,
        command: row.get(8)?,
        working_directory: row.get(9)?,
        truncated: row.get(10)?,
        launch_failure: row.get(11)?,
    })
}
const RECORD_COLUMNS: &str = "id,task_id,started,ended,duration,trigger,status,exit_code,command,directory,truncated,\
    (SELECT detail FROM run_launch_failures WHERE run_id=runs.id)";

fn history(db: &Connection, id: i64) -> Result<Vec<RunRecord>> {
    let mut stmt = db
        .prepare_cached(&format!(
            "SELECT {RECORD_COLUMNS} FROM runs WHERE task_id=?1 ORDER BY id DESC LIMIT 100"
        ))
        .map_err(|_| "无法读取执行历史")?;
    let rows = stmt
        .query_map([id], record)
        .map_err(|_| "无法读取执行历史")?;
    let mut records = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "无法读取执行历史")?;
    for record in &mut records {
        if record.status == "运行中" {
            record.truncated = published_truncation(record.id).unwrap_or(record.truncated);
        }
    }
    Ok(records)
}

fn log_path(run_id: i64) -> Result<PathBuf> {
    Ok(data_dir()?
        .join("scheduled-tasks-logs")
        .join(format!("{run_id}.log")))
}

fn remove_log(run_id: i64) -> Result<()> {
    match std::fs::remove_file(log_path(run_id)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法清理执行日志".into()),
    }
}

fn decode_log(bytes: Vec<u8>, is_cmd: bool) -> String {
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return text,
        Err(error) => error.into_bytes(),
    };
    #[cfg(windows)]
    if is_cmd {
        use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};

        if let Ok(len) = i32::try_from(bytes.len()) {
            // SAFETY: The input is valid for `len` bytes; a null output asks for the required size.
            let needed = unsafe {
                MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
            };
            if let Some(size) = usize::try_from(needed).ok().filter(|size| *size > 0) {
                let mut wide = vec![0_u16; size];
                // SAFETY: The input and output buffers have the lengths passed to Windows.
                let written = unsafe {
                    MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
                };
                if written == needed {
                    return String::from_utf16_lossy(&wide);
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = is_cmd;
    String::from_utf8_lossy(&bytes).into_owned()
}

fn decode_log_tail(bytes: Vec<u8>, is_cmd: bool, truncated: bool) -> String {
    if truncated {
        let offset = bytes.iter().take(3).take_while(|&&byte| byte & 0xc0 == 0x80).count();
        if offset != 0 {
            if let Ok(valid) = std::str::from_utf8(&bytes[offset..]) {
                // A split character must not turn an otherwise UTF-8 tail into OEM text.
                // Without any complete multibyte characters, keep the normal OEM fallback.
                if !is_cmd || !valid.is_ascii() {
                    return valid.to_owned();
                }
            }
        }
    }
    decode_log(bytes, is_cmd)
}

// Valid old lengths never exceed the output limit. Tagged snapshots carry their own flag.
const LOG_FORMAT: u64 = 1 << 63;
const LOG_TRUNCATED: u64 = 1 << 62;

fn published_truncation(id: i64) -> Option<bool> {
    let mut header = [0; 8];
    let mut file = File::open(log_path(id).ok()?).ok()?;
    file.read_exact(&mut header).ok()?;
    let length = u64::from_le_bytes(header);
    (length & LOG_FORMAT != 0).then_some(length & LOG_TRUNCATED != 0)
}

// 旧版只在日志头写入截断标志；一次性补齐终态记录，避免每次刷新都打开历史文件。
fn migrate_log_flags(db: &Connection) -> rusqlite::Result<()> {
    if db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? != 0 {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? == 0 {
        let mut query = tx.prepare("SELECT id FROM runs WHERE status<>'运行中' AND truncated=0")?;
        for id in query.query_map([], |row| row.get::<_, i64>(0))? {
            let id = id?;
            if published_truncation(id) == Some(true) {
                tx.execute("UPDATE runs SET truncated=1 WHERE id=?1", [id])?;
            }
        }
        tx.execute_batch("PRAGMA user_version=1")?;
    }
    tx.commit()
}

fn read_log(db: &Connection, id: i64) -> Result<RunLog> {
    read_log_with(db, id, |path| File::open(path))
}

fn read_log_with(
    db: &Connection,
    id: i64,
    open_file: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<RunLog> {
    // 执行端先原子发布最终输出，再提交终态。读端按相反次序才能避免终态配到旧文件。
    let (mut record, config): (RunRecord, String) = db
        .query_row(
            &format!("SELECT {RECORD_COLUMNS},config FROM runs WHERE id=?1"),
            [id],
            |row| Ok((record(row)?, row.get(12)?)),
        )
        .optional()
        .map_err(|_| "无法读取执行日志")?
        .ok_or("执行记录不存在")?;
    let mut file = match open_file(&log_path(id)?) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && record.status != "成功" => {
            return Ok(RunLog {
                record,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        Err(_) => return Err("无法读取执行日志".into()),
    };
    let size = file.metadata().map_err(|_| "无法读取执行日志")?.len();
    let (stdout, stderr) = if size == 0 {
        (Vec::new(), Vec::new())
    } else {
        let mut header = [0_u8; 8];
        file.read_exact(&mut header)
            .map_err(|_| "无法读取执行日志")?;
        let mut length = u64::from_le_bytes(header);
        if length & LOG_FORMAT != 0 {
            record.truncated = length & LOG_TRUNCATED != 0;
            length &= !(LOG_FORMAT | LOG_TRUNCATED);
        }
        let stdout_len = usize::try_from(length).map_err(|_| "执行日志损坏")?;
        let body_len = usize::try_from(size.checked_sub(8).ok_or("执行日志损坏")?)
            .map_err(|_| "执行日志损坏")?;
        if body_len > 1_000_000 || stdout_len > body_len {
            return Err("执行日志损坏".into());
        }
        let (mut stdout, mut stderr) = (vec![0; stdout_len], vec![0; body_len - stdout_len]);
        file.read_exact(&mut stdout)
            .and_then(|()| file.read_exact(&mut stderr))
            .map_err(|_| "无法读取执行日志")?;
        (stdout, stderr)
    };
    #[cfg(windows)]
    let is_cmd = serde_json::from_str::<Task>(&config)
        .map_err(|_| "定时任务配置损坏")?
        .shell
        .eq_ignore_ascii_case("cmd.exe");
    #[cfg(not(windows))]
    let _ = config;
    #[cfg(not(windows))]
    let is_cmd = false;
    Ok(RunLog {
        stdout: decode_log_tail(stdout, is_cmd, record.truncated),
        stderr: decode_log_tail(stderr, is_cmd, record.truncated),
        record,
    })
}

pub(crate) fn save_pending_results(results: &[crate::runner::Completion]) -> Result<()> {
    let path = data_dir()?.join("scheduled-tasks-results.json");
    let pending = path.with_extension("pending");
    remove_pending(&pending);
    LogWriter { path, pending }.replace(|file| {
        serde_json::to_writer(&mut *file, results)?;
        file.sync_all()
    }).map_err(|_| "无法暂存待补执行结果".to_string())?;
    tracing::warn!(
        event = "scheduled_results_staged", count = results.len(),
        "退出时数据库不可写，已暂存执行结果，下次启动补写"
    );
    Ok(())
}

fn restore_pending_results(db: &mut Connection) -> Result<()> {
    let path = data_dir()?.join("scheduled-tasks-results.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("无法读取待补执行结果".into()),
    };
    let results: Vec<crate::runner::Completion> =
        serde_json::from_slice(&bytes).map_err(|_| "待补执行结果损坏")?;
    for result in &results {
        result.restore(db)?;
    }
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                event = "scheduled_results_cleanup_failed", count = results.len(),
                error_code = ?error.raw_os_error(), category = ?error.kind(),
                "执行结果已补写，暂存文件清理失败，下次启动再清理"
            );
        }
    }
    tracing::info!(
        event = "scheduled_results_restored", count = results.len(),
        "退出前暂存的执行结果已补写"
    );
    Ok(())
}

pub(crate) fn recover() -> Result<()> {
    let mut db = open()?;
    restore_pending_results(&mut db).inspect_err(|reason| {
        tracing::error!(event = "scheduled_results_restore_failed", %reason, "未能恢复暂存结果，停止启动调度");
    })?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法恢复定时任务")?;
    {
        let mut stmt = tx
            .prepare("SELECT id,task_id,started FROM runs WHERE ended IS NULL AND status='运行中'")
            .map_err(|_| "无法读取中断记录")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|_| "无法读取中断记录")?;
        for row in rows {
            let (run_id, task_id, started) = row.map_err(|_| "无法读取中断记录")?;
            remove_pending(&log_path(run_id)?.with_extension("pending"));
            if let Some(truncated) = published_truncation(run_id) {
                tx.execute("UPDATE runs SET truncated=?1 WHERE id=?2", params![truncated, run_id])
                    .map_err(|_| "无法恢复中断日志标记")?;
            }
            tracing::warn!(
                event = "scheduled_run_interrupted",
                task_id,
                run_id,
                elapsed_ms = now().saturating_sub(started),
                category = "interrupted",
                "定时任务执行中断"
            );
        }
    }
    tx.execute(
        "UPDATE runs SET status='中断' WHERE ended IS NULL AND status='运行中'",
        [],
    )
    .map_err(|_| "无法恢复中断记录")?;
    tx.execute("UPDATE tasks SET running_run=NULL,stop=0,manual=0", [])
        .map_err(|_| "无法恢复任务状态")?;
    {
        let mut stmt = tx.prepare("SELECT id,config,next_run FROM checked_tasks WHERE valid_schedule AND enabled=1 AND next_run<=?1").map_err(|_| "无法恢复执行计划")?;
        let rows = stmt
            .query_map([now()], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    decode(r, 1, r.get(0)?, true),
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|_| "无法恢复执行计划")?;
        for row in rows {
            let (id, config, next) = row.map_err(|_| "无法恢复执行计划")?;
            let task = match config {
                Ok(task) => task,
                Err(reason) => {
                    quarantine(&tx, id, &reason)?;
                    continue;
                }
            };
            let next = advance(next, period(&task)?, now());
            tx.execute(
                "UPDATE tasks SET next_run=?1 WHERE id=?2",
                params![next, id],
            )
            .map_err(|_| "无法恢复执行计划")?;
        }
    }
    tx.commit().map_err(|_| "无法提交任务恢复")?;
    cleanup_expired(&db);
    Ok(())
}

pub(crate) fn discard_manual() -> Result<()> {
    open()?
        .execute("UPDATE tasks SET manual=0 WHERE manual=1", [])
        .map(|_| ())
        .map_err(|_| "无法作废未开始的立即执行请求".into())
}

fn advance(next: i64, period: i64, current: i64) -> i64 {
    let count = current.saturating_sub(next) / period + 1;
    next.saturating_add(period.saturating_mul(count))
}

pub(crate) struct Start {
    pub task: Task,
    pub run_id: i64,
    pub started: i64,
    pub inherited_directory: Option<PathBuf>,
}

#[derive(Default)]
pub(crate) struct PollDb(Option<Connection>);

impl PollDb {
    pub(crate) fn with<T>(
        &mut self,
        query: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let conn = match &mut self.0 {
            Some(conn) => conn,
            empty @ None => empty.insert(open_poll()?),
        };
        let result = query(conn);
        if result.is_err() {
            self.0 = None;
        }
        result
    }

    pub(crate) fn poll(&mut self) -> Result<Vec<Start>> {
        self.with(|conn| poll_in(conn, std::env::current_dir))
    }

    pub(crate) fn stop_requested(&mut self, task_id: i64, run_id: i64) -> Result<bool> {
        self.with(|conn| read_stop(conn, task_id, run_id))
    }

    // 与停止请求按同一写锁串行；检查通过至创建进程之间不能提交新的停止请求。
    pub(crate) fn launch<T>(
        task_id: i64,
        run_id: i64,
        spawn: impl FnOnce() -> Option<T>,
    ) -> Result<(Self, Option<T>)> {
        let mut db = open()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "无法锁定启动状态")?;
        tx.busy_timeout(Duration::from_millis(25))
            .map_err(|_| "无法设置轮询等待时间")?;
        let child = if read_stop(&tx, task_id, run_id)? {
            None
        } else {
            spawn()
        };
        drop(tx);
        Ok((Self(Some(db)), child))
    }
}

#[cfg(test)]
pub(crate) fn poll() -> Result<Vec<Start>> {
    PollDb::default().poll()
}

fn poll_in(
    db: &mut Connection,
    current_dir: impl Fn() -> std::io::Result<PathBuf>,
) -> Result<Vec<Start>> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法调度定时任务")?;
    let current = now();
    let mut starts = Vec::new();
    let mut expired = false;
    {
        let mut stmt = tx.prepare_cached(
            "SELECT id,config,enabled,next_run,running_run,manual FROM checked_tasks
             WHERE (manual=1 OR (enabled=1 AND next_run<=?1)) AND valid_schedule",
        ).map_err(|_| "无法读取执行计划")?;
        let rows = stmt
            .query_map([current], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    decode(r, 1, r.get(0)?, r.get(2)?),
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            })
            .map_err(|_| "无法读取执行计划")?;
        for row in rows {
            let (id, config, enabled, next, running, manual) =
                row.map_err(|_| "无法读取执行计划")?;
            let task = match config {
                Ok(task) => task,
                Err(reason) => {
                    quarantine(&tx, id, &reason)?;
                    continue;
                }
            };
            let due = enabled && next.is_some_and(|value| value <= current);
            if due {
                let updated = advance(next.ok_or("执行计划损坏")?, period(&task)?, current);
                tx.execute(
                    "UPDATE tasks SET next_run=?1 WHERE id=?2",
                    params![updated, id],
                )
                .map_err(|_| "无法推进执行计划")?;
            }
            if manual {
                tx.execute("UPDATE tasks SET manual=0 WHERE id=?1", [id])
                    .map_err(|_| "无法处理立即执行请求")?;
            }
            if running.is_some() || (!due && !manual) {
                continue;
            }
            let trigger = if manual { "手动" } else { "周期" };
            let inherited_directory = if task.working_directory.is_empty() {
                current_dir().ok()
            } else {
                None
            };
            let directory = inherited_directory.as_deref().map_or_else(
                || std::borrow::Cow::Borrowed(task.working_directory.as_str()),
                Path::to_string_lossy,
            );
            let snapshot = serde_json::to_string(&task).map_err(|_| "无法保存执行配置快照")?;
            tx.execute("INSERT INTO runs(task_id,started,trigger,status,command,directory,config) VALUES(?1,?2,?3,'运行中',?4,?5,?6)", params![id,current,trigger,task.command,directory.as_ref(),snapshot]).map_err(|_| "无法创建执行记录")?;
            let run_id = tx.last_insert_rowid();
            tx.execute(
                "UPDATE tasks SET running_run=?1,stop=0 WHERE id=?2",
                params![run_id, id],
            )
            .map_err(|_| "无法登记执行状态")?;
            let queued = tx.execute(
                "INSERT INTO expired_run_logs(run_id,task_id)
                 SELECT id,task_id FROM runs WHERE task_id=?1 ORDER BY id DESC LIMIT -1 OFFSET 100",
                [id],
            ).map_err(|_| "无法登记过期执行日志")?;
            if queued != 0 {
                tx.execute("DELETE FROM runs WHERE task_id=?1 AND id IN (SELECT run_id FROM expired_run_logs)", [id])
                    .map_err(|_| "无法清理过期执行记录")?;
                expired = true;
            }
            starts.push(Start {
                task,
                run_id,
                started: current,
                inherited_directory,
            });
        }
    }
    tx.commit().map_err(|_| "无法提交执行计划")?;
    if expired {
        cleanup_expired(db);
    }
    Ok(starts)
}

fn cleanup_expired(db: &Connection) {
    let pending = (|| {
        let mut statement = db.prepare("SELECT task_id,run_id FROM expired_run_logs ORDER BY run_id")?;
        let rows = statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })();
    let Ok(pending) = pending else {
        tracing::warn!(event = "scheduled_log_cleanup_read_failed", "无法读取待清理的执行日志");
        return;
    };
    for (task_id, run_id) in pending {
        if remove_log(run_id).is_err()
            || db.execute("DELETE FROM expired_run_logs WHERE run_id=?1", [run_id]).is_err()
        {
            tracing::warn!(
                event = "scheduled_log_cleanup_failed",
                task_id,
                run_id,
                stage = "retention",
                "清理过期执行日志失败"
            );
        }
    }
}

#[cfg(test)]
fn stop_requested(task_id: i64, run_id: i64) -> Result<bool> {
    PollDb::default().stop_requested(task_id, run_id)
}

fn read_stop(db: &Connection, task_id: i64, run_id: i64) -> Result<bool> {
    db.prepare_cached("SELECT stop FROM checked_tasks WHERE id=?1 AND active_run=?2")
        .map_err(|_| "无法读取停止请求")?
        .query_row(params![task_id, run_id], |r| r.get(0))
        .optional()
        .map(|v| v.unwrap_or(true))
        .map_err(|_| "无法读取停止请求".into())
}

pub(crate) struct LogWriter {
    path: PathBuf,
    pending: PathBuf,
}

fn remove_pending(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(event = "scheduled_log_staging_cleanup_failed", "无法清理未发布的任务日志");
        }
    }
}

impl LogWriter {
    pub(crate) fn new(run_id: i64) -> Result<Self> {
        let path = log_path(run_id)?;
        std::fs::create_dir_all(path.parent().ok_or("无法创建日志目录")?)
            .map_err(|_| "无法创建日志目录")?;
        Ok(Self {
            pending: path.with_extension("pending"),
            path,
        })
    }

    pub(crate) fn write(&mut self, stdout: &[u8], stderr: &[u8], truncated: bool) -> Result<()> {
        let header = LOG_FORMAT | (stdout.len() as u64) | if truncated { LOG_TRUNCATED } else { 0 };
        self.replace(|file| {
            file.write_all(&header.to_le_bytes())?;
            file.write_all(stdout)?;
            file.write_all(stderr)
        })
    }

    fn replace(&self, write: impl FnOnce(&mut File) -> std::io::Result<()>) -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&self.pending)
            .map_err(|_| "无法暂存执行日志")?;
        let result = write(&mut file);
        drop(file);
        let result = result.and_then(|()| std::fs::rename(&self.pending, &self.path));
        if result.is_err() {
            remove_pending(&self.pending);
        }
        result.map_err(|_| "无法保存执行日志".into())
    }
}

#[cfg(test)]
pub(crate) fn finish(
    task_id: i64,
    run_id: i64,
    started: i64,
    ended: i64,
    status: &str,
    exit_code: Option<i32>,
) -> Result<()> {
    finish_with(&mut open()?, task_id, run_id, started..ended, status, exit_code, None)
}

pub(crate) fn finish_with(
    db: &mut Connection,
    task_id: i64,
    run_id: i64,
    time: std::ops::Range<i64>,
    status: &str,
    exit_code: Option<i32>,
    launch_failure: Option<&str>,
) -> Result<()> {
    let ended = time.end;
    let truncated = published_truncation(run_id);
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "无法更新执行结果")?;
    tx.execute(
        "UPDATE runs SET ended=?1,duration=?2,status=?3,exit_code=?4,truncated=coalesce(?6,truncated) WHERE id=?5",
        params![
            ended,
            ended.saturating_sub(time.start),
            status,
            exit_code,
            run_id,
            truncated
        ],
    )
    .map_err(|_| "无法保存执行结果")?;
    if let Some(detail) = launch_failure {
        tx.execute(
            "INSERT INTO run_launch_failures(run_id,detail) VALUES(?1,?2)",
            params![run_id, detail],
        ).map_err(|_| "无法保存启动失败原因")?;
    }
    // A trigger crossed while busy must be skipped even if dispatch could not poll then.
    let due: Option<(Result<Task>, i64)> = tx.query_row(
        "SELECT config,next_run FROM checked_tasks WHERE id=?1 AND valid_schedule AND running_run=?2 AND enabled=1 AND next_run<=?3",
        params![task_id, run_id, ended],
        |row| Ok((decode(row, 0, task_id, true), row.get(1)?)),
    ).optional().map_err(|_| "无法读取到期执行计划")?;
    match due {
        Some((Ok(task), next)) => {
            let next = advance(next, period(&task)?, ended);
            tx.execute(
                "UPDATE tasks SET next_run=?1 WHERE id=?2",
                params![next, task_id],
            )
            .map_err(|_| "无法推进执行计划")?;
        }
        Some((Err(reason), _)) => quarantine(&tx, task_id, &reason)?,
        None => {}
    }
    tx.execute(
        "UPDATE tasks SET running_run=NULL,stop=0 WHERE id=?1 AND running_run=?2",
        params![task_id, run_id],
    )
    .map_err(|_| "无法更新任务状态")?;
    tx.commit().map_err(|_| "无法提交执行结果".into())
}

#[cfg(test)]
mod tests;
