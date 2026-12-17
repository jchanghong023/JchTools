//! 单用户数据库。使用立即事务串行化启动、凭据变更、停止和每笔提交的确认。
#[cfg(windows)]
use crate::windows::protect;
use crate::{now, Form, Phase, Result, Task};
use fs2::FileExt;
use rusqlite::{params, Connection, TransactionBehavior};
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    process::Command,
    time::Duration,
};
use uuid::Uuid;

#[cfg(not(windows))]
fn protect(_: &[u8], _: bool) -> Result<Vec<u8>> {
    Err("W3 凭据仅支持 Windows".into())
}

const DB: &str = "无法读写会议预约状态，请检查用户目录";
fn root() -> Result<PathBuf> {
    let root = jchtools_foundation::xberg_settings::state_dir()?;
    std::fs::create_dir_all(&root).map_err(|_| DB)?;
    Ok(root)
}
pub(crate) fn connect() -> Result<Connection> {
    let path = root()?.join("meeting.sqlite3");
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
    let path = root()?.join("meeting.lock");
    tracing::info!(event="meeting_lease_started", path=%path.display(), "申请会议后台租约");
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
            tracing::info!(event="meeting_lease_contended", path=%path.display(), "会议租约已被占用");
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
        Some(s) => serde_json::from_str(&s).map_err(|_| "预约状态损坏，请先在会议系统核对".into()),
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
    let json = serde_json::to_string(&t).map_err(|_| DB)?;
    tx.execute("UPDATE meeting_state SET task=?1 WHERE id=1", [json])
        .map_err(|_| DB)?;
    tx.commit().map_err(|_| DB)?;
    Ok(result)
}
fn identity(db: &Connection) -> Result<(String, String)> {
    db.query_row(
        "SELECT account,epoch FROM meeting_state WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(|_| DB.into())
}
pub fn account() -> Result<(String, String)> {
    identity(&connect()?)
}

pub(crate) fn credentials(epoch: &str) -> Result<(String, String)> {
    let (account, bytes): (String, Vec<u8>) = connect()?
        .query_row(
            "SELECT account,secret FROM meeting_state WHERE id=1 AND epoch=?1",
            [epoch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| "账号已变更，请重新查询")?;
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
    match &result {
        Ok(()) => tracing::info!(
            event = "meeting_account_change_completed",
            action,
            elapsed_ms,
            "会议账号配置已写入"
        ),
        Err(_) => tracing::error!(
            event = "meeting_account_change_failed",
            action,
            elapsed_ms,
            "会议账号配置未写入"
        ),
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
        request_stop(t);
        db.execute(
            "UPDATE meeting_state SET account=?1,secret=?2,epoch=?3 WHERE id=1",
            params![name, bytes, Uuid::new_v4().to_string()],
        )
        .map_err(|_| DB)?;
        Ok(())
    })
}
pub(crate) fn interrupted(t: &mut Task) {
    if t.pending.is_some() {
        t.finish(Phase::Review, "预约结果待核对 · 后台中断或结果未能保存");
    } else {
        t.finish(Phase::Failed, "后台已中断，未自动重新启动");
    }
}
pub fn snapshot() -> Result<Task> {
    let t = read(&connect()?)?;
    if t.phase.active() && (t.launched == 0 || now().abs_diff(t.launched) > 15000) {
        let Some(_guard) = lease()? else { return Ok(t) };
        return modify(|_, current| {
            if current.id == t.id && current.phase.active() {
                interrupted(current);
            }
            Ok(current.clone())
        });
    }
    Ok(t)
}
pub(crate) fn create(mut form: Form, at: i64, epoch: &str, name: &str) -> Result<Task> {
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
pub fn start(form: Form, epoch: &str) -> Result<()> {
    let (name, _) = credentials(epoch)?;
    let _guard = lease()?.ok_or("已有预约正在运行")?;
    let task = create(form, now(), epoch, &name)?;
    modify(|db, t| {
        if t.phase.active() || t.phase == Phase::Review || t.pending.is_some() {
            return Err("当前任务尚未结束或需要核对".into());
        }
        if identity(db)?.1 != epoch {
            return Err("账号已变更，请重新填写".into());
        }
        *t = task;
        let mut cmd = Command::new(&t.exe);
        cmd.arg("--meeting-booking-service").arg(&t.id);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        // 进程必须等到事务提交并取得租约后才能读取本次任务。
        tracing::info!(event="meeting_service_spawn_started", executable=%t.exe.display(), task_id=%t.id, argument="--meeting-booking-service", "启动会议预约后台");
        let child = cmd.spawn().map_err(|e| {
            tracing::error!(event="meeting_service_spawn_failed", task_id=%t.id, error_type=?e.kind(), error_code=e.raw_os_error(), "会议预约后台启动失败");
            "无法启动会议预约后台"
        })?;
        tracing::info!(event="meeting_service_spawned", task_id=%t.id, peer_pid = child.id(), "会议预约后台进程已创建，等待事务提交和租约");
        Ok(())
    })
}
pub(crate) fn request_stop(t: &mut Task) {
    if t.phase.active() {
        t.phase = Phase::Stopping;
        t.next = 0;
        t.message = "正在停止".into();
    }
}
pub fn stop(id: &str) -> Result<()> {
    modify(|_, t| {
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
pub fn confirm(id: &str, success: bool) -> Result<()> {
    modify(|_, t| {
        if t.phase != Phase::Review || t.id != id {
            return Err("请核对当前任务".into());
        }
        t.pending = None;
        if success {
            t.finish(Phase::Confirmed, "人工确认已订到");
        } else {
            t.finish(Phase::Rejected, "人工确认未订到");
        }
        Ok(())
    })
}
pub(crate) fn running(id: &str) -> Result<bool> {
    let t = read(&connect()?)?;
    Ok(t.id == id && t.phase == Phase::Running && now() < t.start)
}
