//! 单用户数据库。使用立即事务串行化启动、凭据变更、停止和每笔提交的确认。
#[cfg(windows)]
use crate::windows::protect;
use crate::{now, Form, Phase, Result, StartError, Task};
use fs2::FileExt;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
#[cfg(not(windows))]
use std::process::Command;
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    time::Duration,
};
use uuid::Uuid;

#[cfg(not(windows))]
fn protect(_: &[u8], _: bool) -> Result<Vec<u8>> {
    Err("W3 凭据仅支持 Windows".into())
}

pub(crate) const DB: &str = "无法读写会议预约状态，请检查用户目录";
pub(crate) const SAVING_RESULT: &str = "存储异常，正在补存预约结果";
const UNKNOWN_ACCOUNT: &str = "无法核对原预约账号，保留原提交，不会自动重订";

pub(crate) fn credential_wait_reason(t: &Task) -> &'static str {
    if t.account.is_empty() && t.pending.is_some() {
        UNKNOWN_ACCOUNT
    } else {
        "等待原预约账号或凭据恢复"
    }
}

fn storage_error(reason: &str) -> &'static str {
    tracing::error!(event = "meeting_storage_unavailable", reason, "无法访问会议预约存储");
    DB
}

#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<tempfile::TempDir>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn root() -> Result<PathBuf> {
    TEST_DIR.with(|dir| {
        let mut slot = dir.borrow_mut();
        if slot.is_none() {
            *slot = Some(tempfile::tempdir().map_err(|e| e.to_string())?);
        }
        match slot.as_ref() {
            Some(d) => Ok(d.path().to_owned()),
            None => Err(DB.into()),
        }
    })
}

/// 仅供本包离线 UT 隔离状态；每个测试线程在用例开始时调用，替换临时目录。
#[cfg(test)]
pub(crate) fn reset_for_test() -> Result<()> {
    let fresh = tempfile::tempdir().map_err(|e| e.to_string())?;
    TEST_DIR.with_borrow_mut(|dir| *dir = Some(fresh));
    Ok(())
}

#[cfg(not(test))]
fn root() -> Result<PathBuf> {
    jchtools_foundation::app_paths::state_dir().map_err(|e| storage_error(&e).into())
}
fn data_dir() -> Result<PathBuf> {
    use jchtools_foundation::app_paths::{group_dir, Group};
    group_dir(&root()?, Group::Meeting).map_err(|e| storage_error(&e).into())
}

pub(crate) fn observe() -> Result<Option<Connection>> {
    existing(OpenFlags::SQLITE_OPEN_READ_ONLY)
}

// 恢复时 SQLite 可能需要先回滚崩溃留下的热日志。没有数据库时仍不建档。
pub(crate) fn recovery_reader() -> Result<Option<Connection>> {
    existing(OpenFlags::SQLITE_OPEN_READ_WRITE)
}

fn existing(flags: OpenFlags) -> Result<Option<Connection>> {
    use jchtools_foundation::app_paths::{read_group_dir, Group};
    let path = read_group_dir(&root()?, Group::Meeting)
        .map_err(|e| storage_error(&e))?
        .join("meeting.sqlite3");
    match path.try_exists() {
        Ok(false) => Ok(None),
        Ok(true) => Connection::open_with_flags(path, flags)
            .map(Some)
            .map_err(|e| storage_error(&e.to_string()).into()),
        Err(_) => Err(DB.into()),
    }
}

pub(crate) fn connect() -> Result<Connection> {
    let path = data_dir()?.join("meeting.sqlite3");
    let db = Connection::open(path).map_err(|_| DB)?;
    db.busy_timeout(Duration::from_secs(4)).map_err(|_| DB)?;
    db.execute_batch("PRAGMA synchronous=FULL;")
        .map_err(|_| DB)?;
    if !db.table_exists(None, c"meeting_state").map_err(|_| DB)? {
        db.execute_batch(concat!(
            "BEGIN IMMEDIATE;",
            include_str!("schema.sql"),
            "COMMIT;"
        ))
        .map_err(|_| DB)?;
    }
    Ok(db)
}

pub(crate) fn lease() -> Result<Option<File>> {
    data_dir()?;
    let path = root()?.join("meeting.lock");
    tracing::debug!(event="meeting_lease_started", path=%path.display(), "申请会议后台租约");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| { tracing::warn!(event="meeting_lease_failed", path=%path.display(), error_type=?e.kind(), error_code=e.raw_os_error(), "无法打开会议租约"); DB })?;
    match FileExt::try_lock_exclusive(&lock) {
        Ok(()) => {
            tracing::info!(event="meeting_lease_acquired", path=%path.display(), "取得会议租约");
            Ok(Some(lock))
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            tracing::debug!(event="meeting_lease_contended", path=%path.display(), "会议租约已被占用");
            Ok(None)
        }
        Err(e) => {
            tracing::warn!(event="meeting_lease_failed", path=%path.display(), error_type=?e.kind(), error_code=e.raw_os_error(), "会议租约失败");
            Err(DB.into())
        }
    }
}
pub(crate) fn read(db: &Connection) -> Result<Task> {
    let json: Option<String> = db
        .query_row("SELECT task FROM meeting_state WHERE id=1", [], |r| {
            r.get(0)
        })
        .map_err(|_| DB)?;
    match json {
        None => Ok(Task::default()),
        Some(s) => serde_json::from_str(&s).map_err(|_| "预约状态损坏，无法读取任务".into()),
    }
}
pub(crate) fn modify<T>(f: impl FnOnce(&Connection, &mut Task) -> Result<T>) -> Result<T> {
    transaction(&mut connect()?, f)
}
pub(crate) fn transaction<T>(
    db: &mut Connection,
    f: impl FnOnce(&Connection, &mut Task) -> Result<T>,
) -> Result<T> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB)?;
    let mut t = read(&tx)?;
    let result = f(&tx, &mut t)?;
    write(&tx, &t)?;
    tx.commit().map_err(|_| DB)?;
    Ok(result)
}

fn write(db: &Connection, task: &Task) -> Result<()> {
    let json = serde_json::to_string(task).map_err(|_| DB)?;
    db.execute("UPDATE meeting_state SET task=?1 WHERE id=1", [json])
        .map_err(|_| DB)?;
    Ok(())
}
pub(crate) fn identity(db: &Connection) -> Result<(String, String)> {
    db.query_row(
        "SELECT account,epoch FROM meeting_state WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(|_| DB.into())
}
pub fn account() -> Result<(String, String)> {
    match observe()? {
        Some(db) => identity(&db),
        None => Ok((String::new(), String::new())),
    }
}

pub(crate) fn credentials(epoch: &str) -> Result<(String, String)> {
    let (account, bytes): (String, Vec<u8>) = connect()?
        .query_row(
            "SELECT account,secret FROM meeting_state WHERE id=1 AND epoch=?1",
            [epoch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| DB)?
        .ok_or("账号已变更，请重新查询")?;
    if account.is_empty() || bytes.is_empty() {
        return Err("请先在设置页保存 W3 账号密码".into());
    }
    let password = String::from_utf8(protect(&bytes, false)?).map_err(|_| "请重新保存 W3 密码")?;
    Ok((account, password))
}
pub(crate) fn resolve(user: &str, password: &str) -> Result<(String, String)> {
    let name = user.trim();
    if name.is_empty() {
        return Err("请输入 W3 账号".into());
    }
    if !password.is_empty() {
        return Ok((name.into(), password.into()));
    }
    let (saved, epoch) = account()?;
    if saved != name {
        return Err("请输入密码".into());
    }
    credentials(&epoch)
}
pub fn configure(pair: Option<(&str, &str)>) -> Result<()> {
    let action = if pair.is_some() { "save" } else { "clear" };
    let _scope = jchtools_foundation::logging::operation_span("meeting", "configure").entered();
    let started = std::time::Instant::now();
    tracing::info!(
        event = "meeting_account_change_started",
        action,
        account = pair.map(|(name, _)| name),
        "更新会议账号配置"
    );
    let result = configure_inner(pair);
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    if result.is_ok() {
        tracing::info!(
            event = "meeting_account_change_completed",
            action,
            elapsed_ms,
            "会议账号配置已写入"
        );
    } else {
        tracing::error!(
            event = "meeting_account_change_failed",
            action,
            elapsed_ms,
            "会议账号配置未写入"
        );
    }
    result
}
fn configure_inner(pair: Option<(&str, &str)>) -> Result<()> {
    let (name, bytes) = if let Some((user, password)) = pair {
        if password.is_empty() {
            return Err("请填写新密码，已保存的密码无需重复保存".into());
        }
        let (name, secret) = resolve(user, password)?;
        (name, protect(secret.as_bytes(), true)?)
    } else {
        (String::new(), Vec::new())
    };
    modify(|db, t| {
        let epoch = Uuid::new_v4().to_string();
        let (old, version) = identity(db)?;
        if t.phase.active() && t.phase != Phase::Stopping {
            restore_account(t, old, &version);
            if !name.is_empty() && t.account == name {
                t.epoch.clone_from(&epoch);
                t.auth_blocked = false;
                t.message = "原账号凭据已更新".into();
            } else {
                t.epoch.clear();
                t.message = if t.account.is_empty() && t.pending.is_some() {
                    UNKNOWN_ACCOUNT
                } else {
                    "等待恢复原预约账号"
                }
                .into();
            }
            t.log(&t.message.clone());
        }
        db.execute(
            "UPDATE meeting_state SET account=?1,secret=?2,epoch=?3 WHERE id=1",
            params![name, bytes, epoch],
        )
        .map_err(|_| DB)?;
        Ok(())
    })
}
fn restore_account(t: &mut Task, account: String, epoch: &str) {
    // 旧版只保留掩码，后缀相同不能证明是同一个账号。
    if t.account.is_empty() && !epoch.is_empty() && t.epoch == epoch {
        t.account = account;
    }
}

pub(crate) fn interrupted(t: &mut Task) {
    if t.phase == Phase::Stopping {
        t.finish_stopping(Phase::Stopped, "已停止");
    } else if now() >= t.start {
        t.finish_stopping(Phase::Expired, "已到会议开始时间");
    } else if t.phase.active() {
        // 旧版也可能已在等待下一次核实，但只保存了“名称 (ID)”。
        if t.pending.is_some() && t.room_id.is_empty() {
            if let Some((_, suffix)) = t.room.rsplit_once(" (") {
                t.room_id = suffix.trim_end_matches(')').into();
            }
        }
        if t.phase == Phase::Waiting {
            return;
        }
        if t.pending.is_some() {
            t.phase = Phase::Waiting;
            t.next = 0;
            t.message = "正在恢复预约结果查询".into();
        } else {
            t.schedule(now(), t.limited_until);
        }
        t.log(&t.message.clone());
    }
}
pub(crate) fn prepare_recovery(db: &Connection, t: &mut Task) -> Result<Task> {
    interrupted(t);
    if t.phase.active() {
        let (name, epoch) = identity(db)?;
        restore_account(t, name, &epoch);
        if t.account.is_empty() && t.pending.is_some() && t.message != UNKNOWN_ACCOUNT {
            t.message = UNKNOWN_ACCOUNT.into();
            t.log(UNKNOWN_ACCOUNT);
        }
    }
    t.launched = 0;
    Ok(t.clone())
}

pub fn snapshot() -> Result<Task> {
    #[cfg(all(windows, not(test)))]
    return snapshot_with(|| {
        jchtools_foundation::background_runtime::query_status().is_ok_and(|status| {
            status.capabilities.iter().any(|item| {
                item.capability == jchtools_foundation::tool_catalog::CapabilityKey::MeetingBooking
                    && item.reason.as_deref() == Some(SAVING_RESULT)
            })
        })
    });
    #[cfg(any(not(windows), test))]
    return snapshot_with(|| false);
}

pub(crate) fn snapshot_with(saving_result: impl FnOnce() -> bool) -> Result<Task> {
    let Some(db) = observe()? else {
        return Ok(Task::default());
    };
    let mut task = read(&db)?;
    if task.phase.active() {
        // 同步请求仍收尾时，读取界面不等远端响应，也不写业务记录。
        if now() >= task.start && task.phase != Phase::Stopping {
            request_stop(&mut task);
            task.message = "正在停止 · 已到会议开始时间".into();
        }
        if saving_result() {
            task.message = if task.phase == Phase::Stopping {
                format!("正在停止 · {SAVING_RESULT}")
            } else {
                SAVING_RESULT.into()
            };
        }
    }
    Ok(task)
}
pub(crate) fn create(
    mut form: Form,
    at: i64,
    epoch: &str,
    name: &str,
) -> std::result::Result<Task, StartError> {
    let (start, duration) = form.prepare(at)?;
    let anchor = at - (at + 28_800_000).rem_euclid(86_400_000);
    let mut t = Task {
        id: Uuid::new_v4().to_string(),
        owner: format!(
            "***{}",
            name.chars()
                .skip(name.chars().count().saturating_sub(4))
                .collect::<String>()
        ),
        form,
        start,
        duration,
        anchor,
        last: at,
        launched: at,
        epoch: epoch.into(),
        account: name.into(),
        exe: std::env::current_exe().map_err(|_| DB)?,
        ..Task::default()
    };
    t.schedule(at, 0);
    if t.form.immediate {
        t.next = at;
        t.message = "正在启动".into();
    }
    t.log("预约任务已启动");
    Ok(t)
}
pub fn start(form: Form, epoch: &str) -> std::result::Result<(), StartError> {
    start_with(form, epoch, spawn)
}

fn start_with(
    form: Form,
    epoch: &str,
    activate: impl FnOnce(&Task) -> Result<()>,
) -> std::result::Result<(), StartError> {
    let (name, _) = credentials(epoch)?;
    let _guard = lease()?.ok_or("已有预约正在运行")?;
    let task = create(form, now(), epoch, &name)?;
    modify(|db, t| {
        #[cfg(windows)]
        if jchtools_foundation::app_exit::paused() {
            return Err("正在退出秒启工具箱，不能启动会议预约".into());
        }
        if t.phase.active() {
            return Err("当前任务尚未结束".into());
        }
        if identity(db)?.1 != epoch {
            return Err("账号已变更，请重新填写".into());
        }
        *t = task;
        activate(t)
    })
    .map_err(StartError::Operation)
}

fn spawn(t: &Task) -> Result<()> {
    #[cfg(windows)]
    return jchtools_foundation::app_exit::ControlEndpoint::Background
        .activate(&format!("meeting:{}", t.id))
        .map(|_| ());
    #[cfg(not(windows))]
    return spawn_standalone(t);
}

#[cfg(not(windows))]
fn spawn_standalone(t: &Task) -> Result<()> {
    let mut cmd = Command::new(&t.exe);
    cmd.arg("--meeting-booking-service").arg(&t.id);
    // 进程必须等到事务提交并取得租约后才能读取本次任务。
    tracing::info!(event="meeting_service_spawn_started", executable=%t.exe.display(), task_id=%t.id, argument="--meeting-booking-service", "启动会议预约后台");
    let child = cmd.spawn().map_err(|e| {
        tracing::error!(event="meeting_service_spawn_failed", task_id=%t.id, error_type=?e.kind(), error_code=e.raw_os_error(), "会议预约后台启动失败");
        "无法启动会议预约后台"
    })?;
    tracing::debug!(event="meeting_service_spawned", task_id=%t.id, peer_pid = child.id(), "会议预约后台进程已创建，等待事务提交和租约");
    Ok(())
}
pub(crate) fn request_stop(t: &mut Task) {
    if t.phase.active() {
        t.phase = Phase::Stopping;
        t.next = 0;
        t.message = "正在停止".into();
    }
}
pub fn stop(id: &str) -> Result<()> {
    stop_in(&mut connect()?, id)
}

#[cfg(windows)]
pub(crate) fn startup_visible(db: &mut Connection, id: &str) -> Result<bool> {
    // 启动端持有立即事务直至收到退出登记回执。预检必须等它提交或回滚，
    // 否则退出可能在旧快照中漏掉已获受理但尚未提交的新任务。
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB)?;
    let task = read(&tx)?;
    let active = task.id == id && task.phase.active();
    tx.commit().map_err(|_| DB)?;
    Ok(active)
}

pub(crate) fn stop_in(db: &mut Connection, id: &str) -> Result<()> {
    transaction(db, |_, t| {
        if t.id == id {
            request_stop(t);
        }
        Ok(())
    })
}
pub fn clear_logs(id: &str) -> Result<()> {
    modify(|_, t| {
        if t.id == id {
            t.logs.clear();
        }
        Ok(())
    })
}
// 发送交接与停止、改密采用同一个立即事务串行化；不跨同步网络调用持锁。
pub(crate) fn authorize_submission(
    task: &Task,
    key: &str,
    ready: impl FnOnce(i64) -> bool,
) -> Result<Option<i64>> {
    let mut db = connect()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB)?;
    let mut current = read(&tx)?;
    if current.id != task.id
        || current.phase != Phase::Running
        || current.pending.as_deref() != Some(key)
        || current.epoch != task.epoch
        || identity(&tx)?.1 != task.epoch
    {
        return Ok(None);
    }
    let at = now();
    if at >= current.start || !ready(at) {
        return Ok(None);
    }
    if task.next == 0 {
        let boundary = task.boundary_at(at);
        if boundary > current.last {
            current.last = boundary;
            write(&tx, &current)?;
        }
    }
    tx.commit().map_err(|_| DB)?;
    Ok(Some(at))
}

pub(crate) fn running(id: &str, epoch: &str) -> Result<bool> {
    let db = connect()?;
    let t = read(&db)?;
    Ok(t.id == id
        && t.phase == Phase::Running
        && now() < t.start
        && t.epoch == epoch
        && identity(&db)?.1 == epoch)
}

#[cfg(all(test, windows))]
#[path = "tests/store_lifecycle.rs"]
mod lifecycle_tests;
