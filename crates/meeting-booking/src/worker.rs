//! 每次启动只处理指定任务。处理网络请求时不持有数据库写锁。
use crate::{
    api::{self, Booking, Client, Error},
    now, store, Phase, Result, Room, Task,
};
#[cfg(windows)]
use jchtools_foundation::app_exit::{self, Phase as ExitPhase};
use std::{
    cell::Cell,
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(windows)]
mod origin;

const POLL: Duration = Duration::from_millis(250);

fn exit_paused() -> bool {
    #[cfg(windows)]
    {
        app_exit::paused()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn exit_request(
    phase: ExitPhase,
    id: &str,
    connect: impl FnOnce() -> Result<rusqlite::Connection>,
) -> Result<Vec<String>> {
    match phase {
        ExitPhase::Prepare => {
            if store::startup_visible(&mut connect()?, id)? {
                return Ok(vec!["会议预约".into()]);
            }
        }
        ExitPhase::Cancel => {}
        ExitPhase::Stop => store::stop_in(&mut connect()?, id)?,
    }
    Ok(Vec::new())
}

fn change<T>(id: &str, f: impl FnOnce(&mut Task) -> Result<T>) -> Result<T> {
    store::modify(|_, t| {
        if t.id != id {
            return Err("任务已更换".into());
        }
        f(t)
    })
}
fn log(id: &str, msg: &str) -> Result<()> {
    change(id, |t| {
        t.log(msg);
        Ok(())
    })
}
fn stopped(t: &mut Task) -> bool {
    if !t.phase.active() {
        return true;
    }
    if t.phase == Phase::Stopping {
        t.finish_stopping(Phase::Stopped, "已停止");
        return true;
    }
    if now() >= t.start {
        t.finish_stopping(Phase::Expired, "已到会议开始时间");
        return true;
    }
    false
}
// 尚未发送的请求等待退出决定，同时保留账号版本和任务状态校验。
fn may_request(t: &Task) -> Result<bool> {
    while store::running(&t.id, &t.epoch)? {
        if !exit_paused() {
            return Ok(true);
        }
        sleep(POLL);
    }
    Ok(false)
}

fn wait(t: &Task, until: i64) -> Result<bool> {
    loop {
        if !may_request(t)? {
            return Ok(false);
        }
        let left = until.saturating_sub(now());
        if left <= 0 {
            return Ok(true);
        }
        let delay = POLL.min(Duration::from_millis(left.unsigned_abs()));
        #[cfg(test)]
        if let Some(at) = crate::tests::CLOCK.get() {
            crate::tests::CLOCK.set(Some(at + left.min(250)));
            continue;
        }
        sleep(delay);
    }
}

pub(crate) enum Outcome {
    Next,
    Later(i64),
    Stop,
    Failed(Error),
    Success,
}

fn failure(e: Error) -> Outcome {
    match e {
        Error::Network => Outcome::Later(0),
        Error::Rate(until) => Outcome::Later(until),
        Error::Cancelled => Outcome::Stop,
        other => Outcome::Failed(other),
    }
}

fn mark(t: &mut Task, room: &Room) -> Result<String> {
    if t.pending.is_some() || t.phase != Phase::Running {
        return Err("存在未结束的预约".into());
    }
    let key = Uuid::new_v4().to_string();
    t.room_id = room.key();
    t.room = format!("{} ({})", room.name, room.key());
    t.pending = Some(key.clone());
    t.message = "正在预约".into();
    t.next = 0;
    t.log(&format!("尝试预约 {}", room.name));
    Ok(key)
}

fn settle(t: &mut Task, key: &str, result: &api::Reply<Booking>) -> Result<()> {
    if t.pending.as_deref() != Some(key) {
        return Err("提交标识已变化".into());
    }
    match result {
        Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
            if !stopped(t) {
                t.message = "正在查询预约结果".into();
                t.log(&t.message.clone());
            }
            return Ok(());
        }
        Ok(Booking::Success) => t.finish(Phase::Success, "预约成功"),
        Ok(Booking::Rejected(reason)) => t.log(&format!("{} · {reason}", t.room)),
        Ok(Booking::Refresh) => t.log("登录状态已失效"),
        Ok(Booking::Limited(until)) => {
            t.remember_limit(*until);
            t.log("预约请求被限流");
        }
        Err(_) => {}
    }
    t.pending = None;
    Ok(())
}

// 写入失败只重试本地事务，绝不重放网络提交。
fn persist<T>(id: &str, update: impl FnMut(&mut Task) -> Result<T>) -> Result<T> {
    persist_with(id, update, || sleep(Duration::from_secs(1)))
}

fn persist_with<T>(
    id: &str,
    mut update: impl FnMut(&mut Task) -> Result<T>,
    mut retry: impl FnMut(),
) -> Result<T> {
    use jchtools_foundation::background_runtime::Status;
    let mut retrying = false;
    loop {
        match change(id, &mut update) {
            Err(e) if e == store::DB => {
                if !retrying {
                    publish_status(Status::Working, Some(store::SAVING_RESULT));
                    retrying = true;
                }
                tracing::error!(
                    event = "meeting_settle_failed",
                    decision = "retry_save",
                    "存储异常，正在重试保存预约结果"
                );
                retry();
            }
            result => {
                if retrying {
                    publish_status(Status::Working, None);
                    tracing::info!(
                        event = "meeting_settle_retry_finished",
                        saved = result.is_ok(),
                        "预约结果补存结束"
                    );
                }
                return result;
            }
        }
    }
}

fn record_failure(id: &str, message: &str, e: Error) -> Result<Outcome> {
    persist(id, |t| {
        remember_failure(t, message, e);
        Ok(())
    })?;
    Ok(failure(e))
}

fn remember_failure(t: &mut Task, message: &str, e: Error) {
    if let Error::Rate(until) = e {
        t.remember_limit(until);
    }
    t.log(message);
}

fn verify(client: &mut Client, task: &Task, key: &str) -> Result<Outcome> {
    let id = &task.id;
    let current = store::read(&store::connect()?)?;
    if current.id != *id
        || current.pending.as_deref() != Some(key)
        || current.epoch != task.epoch
        || current.phase != Phase::Running
    {
        return Ok(Outcome::Stop);
    }
    let cancel = || !may_request(task).unwrap_or(false);
    let _scope = tracing::info_span!("meeting_verify",task_id=%id,submission_id=%key).entered();
    for retry in [false, true] {
        if cancel() {
            return Ok(Outcome::Stop);
        }
        let found = match client.booked(&current, &cancel) {
            Ok(found) => found,
            Err(Error::Cancelled) => return Ok(Outcome::Stop),
            Err(e) => {
                return record_failure(
                    id,
                    &format!("查询预约结果失败 · {} {}", client.last_status, e.text()),
                    e,
                );
            }
        };
        if !found && !retry {
            persist(id, |t| {
                if t.phase == Phase::Running && t.epoch == task.epoch && now() < t.start {
                    t.message = "未查到预约，5 秒后复查".into();
                    t.log(&t.message.clone());
                }
                Ok(())
            })?;
            if !wait(task, now() + 5000)? {
                return Ok(Outcome::Stop);
            }
            continue;
        }
        return persist(id, |t| {
            Ok(complete_verification(t, &current, key, found))
        });
    }
    Ok(Outcome::Later(0))
}

fn complete_verification(t: &mut Task, original: &Task, key: &str, found: bool) -> Outcome {
    // 已取得的确认属于原账号及原提交，不受随后停止、到点或改密影响。
    if !t.phase.active() || t.account != original.account || t.pending.as_deref() != Some(key) {
        return Outcome::Stop;
    }
    if found {
        t.finish(Phase::Success, "查询确认预约成功");
        return Outcome::Success;
    }
    t.pending = None;
    t.log(&format!("{} · 两次查询均未订到", t.room));
    if stopped(t) || t.epoch != original.epoch {
        return Outcome::Stop;
    }
    t.message = "正在预约".into();
    Outcome::Next
}

struct SubmissionWindow<'a> {
    task: &'a Task,
    immediate_floor: Cell<i64>,
}

impl<'a> SubmissionWindow<'a> {
    fn new(task: &'a Task) -> Self {
        Self {
            task,
            immediate_floor: Cell::new(if task.next == 0 {
                task.boundary_at(task.last) + 100
            } else {
                0
            }),
        }
    }

    fn target(&self, at: i64) -> Option<i64> {
        let t = self.task;
        if t.next != 0 {
            return (at < t.next.saturating_add(t.form.period())).then(|| t.target());
        }
        let target = self.immediate_floor.get().max(t.boundary_at(at) + 100);
        self.immediate_floor.set(target);
        Some(target)
    }

    fn wait_ready(&self) -> Result<bool> {
        // 登记前和真正发送前均检查，避免回拨、休眠或本地写入延迟造成误发。
        loop {
            if !may_request(self.task)? {
                return Ok(false);
            }
            let at = now();
            let Some(target) = self.target(at) else {
                return Ok(false);
            };
            if at >= target {
                return Ok(true);
            }
            if !wait(self.task, target)? {
                return Ok(false);
            }
        }
    }

    fn authorize(&self, key: &str) -> bool {
        if !self.wait_ready().unwrap_or(false) {
            return false;
        }
        let Ok(Some(at)) = store::authorize_submission(self.task, key, |at| {
            !exit_paused() && self.target(at).is_some_and(|target| at >= target)
        }) else {
            return false;
        };
        let target = self.target(at);
        let handoff = now();
        if handoff >= self.task.start
            || exit_paused()
            || self.target(handoff).is_none_or(|target| handoff < target)
        {
            return false;
        }
        tracing::info!(
            event = "meeting_submit_time",
            target_ms = target,
            sent_ms = handoff,
            delay_ms = target.map(|ms| handoff - ms),
            "发起预约提交"
        );
        true
    }
}

fn try_room(client: &mut Client, window: &SubmissionWindow<'_>, room: &Room) -> Result<Outcome> {
    let t = window.task;
    let chain = jchtools_foundation::logging::new_operation_id();
    let _scope =
        tracing::info_span!("booking_chain", operation_id = %chain, task_id = %t.id).entered();
    let mut attempt = 0u32;
    let mut refreshed = false;
    let mut retried = false;
    let id = &t.id;
    let cancel = || !may_request(t).unwrap_or(false);
    loop {
        if !window.wait_ready()? {
            return Ok(Outcome::Stop);
        }
        let Some(key) = change(id, |current| {
            if stopped(current) || current.epoch != t.epoch {
                return Ok(None);
            }
            mark(current, room).map(Some)
        })?
        else {
            return Ok(Outcome::Stop);
        };
        attempt += 1;
        let _attempt =
            tracing::info_span!("submission", submission_id = %key, submission_attempt = attempt)
                .entered();
        let sent = Cell::new(false);
        let response = client.book(room, t, &|| {
            let authorized = window.authorize(&key);
            sent.set(authorized);
            !authorized
        });
        let uncertain = matches!(
            response,
            Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect)
        );
        let query_result = persist(id, |current| {
            if !client.last_status.is_empty() {
                current.log(&format!("预约响应 · {}", client.last_status));
            }
            if let Err(e) = response {
                current.log(&format!("预约请求 · {}", e.text()));
            }
            let result = if uncertain && !sent.get() {
                &Err(Error::Cancelled)
            } else {
                &response
            };
            settle(current, &key, result)?;
            Ok(current.phase == Phase::Running
                && current.pending.as_deref() == Some(key.as_str())
                && current.epoch == t.epoch)
        })?;
        let decision = match &response {
            Ok(Booking::Success) => "success",
            _ if uncertain && !sent.get() => "not_sent",
            _ if uncertain && query_result => "query_result",
            _ if uncertain => "retain_unconfirmed",
            Ok(Booking::Rejected(_)) => "next_room",
            Ok(Booking::Limited(_)) if retried => "next_round",
            Ok(Booking::Limited(_)) => "wait_then_retry",
            Ok(Booking::Refresh) if !refreshed => "refresh_then_retry",
            _ => "stop_attempt",
        };
        let rejection = match &response {
            // Booking::Rejected 的文本仅由本地预约业务码生成，不包含对端正文。
            Ok(Booking::Rejected(reason)) => Some(reason.as_str()),
            _ => None,
        };
        tracing::info!(
            event = "meeting_booking_decision",
            decision,
            reason = rejection,
            "已保存预约结果及后续处理决定"
        );
        match response {
            Ok(Booking::Success) => return Ok(Outcome::Success),
            _ if uncertain && query_result => return verify(client, t, &key),
            _ if uncertain && sent.get() => return Ok(Outcome::Stop),
            Ok(Booking::Unknown) => return Ok(Outcome::Later(0)),
            Ok(Booking::Rejected(_)) => return Ok(Outcome::Next),
            Ok(Booking::Limited(until)) => {
                if retried {
                    return Ok(Outcome::Later(until));
                }
                retried = true;
                if !wait(t, until)? {
                    return Ok(Outcome::Stop);
                }
            }
            Ok(Booking::Refresh) => {
                if refreshed {
                    return Ok(Outcome::Failed(Error::Auth));
                }
                refreshed = true;
                if let Err(e) = client.recover(&cancel) {
                    return record_failure(id, e.text(), e);
                }
            }
            Err(e) => return Ok(failure(e)),
        }
    }
}

pub(crate) fn round(client: &mut Client, t: &Task) -> Result<Outcome> {
    let id = &t.id;
    if let Some(key) = &t.pending {
        return match verify(client, t, key)? {
            // 跨轮或进程恢复没有上一轮的候选游标及重试预算；结束旧轮。
            Outcome::Next => Ok(Outcome::Later(0)),
            other => Ok(other),
        };
    }
    let mut rooms = match client.search(&t.form.keyword, t.form.capacity, &|| {
        !may_request(t).unwrap_or(false)
    }) {
        Ok(list) => list,
        Err(e) => {
            return record_failure(
                id,
                &format!("查询会议室失败 · {} {}", client.last_status, e.text()),
                e,
            );
        }
    };
    if let Some(keys) = &t.form.selection {
        rooms.retain(|r| keys.contains(&r.key()));
    }
    let ready = now();
    tracing::info!(
        event = "meeting_rooms_ready",
        prepared_ms = ready,
        candidates = rooms.len(),
        "会议室筛选完成"
    );
    change(id, |current| {
        if current.phase == Phase::Running && current.epoch == t.epoch {
            current.log(&format!(
                "第 {} 轮，匹配 {} 间会议室",
                t.rounds,
                rooms.len()
            ));
            if !rooms.is_empty() && t.next != 0 && ready < t.target() {
                current.message = format!("已查房，计划提交 {}", t.target_text());
            }
        }
        Ok(())
    })?;
    let window = SubmissionWindow::new(t);
    for room in rooms {
        if room.limit.is_some_and(|m| t.duration.unsigned_abs() > m) {
            if !may_request(t)? {
                return Ok(Outcome::Stop);
            }
            log(id, &format!("{} · 超过最长预约时长", room.name))?;
            continue;
        }
        match try_room(client, &window, &room)? {
            Outcome::Next => {}
            other => return Ok(other),
        }
    }
    Ok(Outcome::Later(0))
}

fn wait_for_credentials(t: &mut Task, reason: &str) {
    t.auth_blocked = true;
    t.message = format!("{reason} · 等待重新保存原账号凭据");
    t.log(&t.message.clone());
}

fn schedule(t: &mut Task, until: i64, reason: &str) {
    t.schedule(now(), until);
    if !reason.is_empty() {
        t.message = format!("{reason} · {}", t.message);
    }
    t.log(&t.message.clone());
}

// 只保留确因退出确认暂停的当轮；休眠错过、换账号和跨周期都不能补跑。
#[derive(Default)]
struct PausedRound {
    boundary: Option<i64>,
    epoch: String,
}

impl PausedRound {
    fn observe(&mut self, task: &Task, at: i64) {
        if task.phase == Phase::Waiting
            && !task.immediate()
            && task.pending.is_none()
            && at < task.target()
            && (self.boundary != Some(task.next) || self.epoch != task.epoch)
        {
            self.boundary = Some(task.next);
            self.epoch.clone_from(&task.epoch);
        }
    }

    fn begin(&mut self, task: &mut Task, at: i64, cancelled: Option<(i64, i64)>) -> bool {
        let target = task.target();
        let resumed = self.boundary.take() == Some(task.next)
            && self.epoch == task.epoch
            && cancelled.is_some_and(|(start, end)| start <= target && target <= end && end <= at)
            && at < task.next.saturating_add(task.form.period());
        if resumed {
            start_round(task, at)
        } else {
            begin(task, at)
        }
    }
}

pub(crate) fn begin(t: &mut Task, at: i64) -> bool {
    if t.pending.is_none() && !t.immediate() && at >= t.target() && at < t.start {
        t.schedule(at, 0);
        return false;
    }
    start_round(t, at)
}

fn start_round(t: &mut Task, at: i64) -> bool {
    if at < t.wake_at() || at >= t.start {
        return false;
    }
    if t.immediate() {
        t.next = 0;
    }
    t.phase = Phase::Running;
    // 预查失败或无房时，本轮边界也已经消费。
    t.last = at.max(t.next).max(t.last);
    let verifying = t.pending.is_some();
    t.message = if verifying {
        "正在查询预约结果".into()
    } else if t.next == 0 {
        "正在查询会议室".into()
    } else {
        format!("正在查房，计划提交 {}", t.target_text())
    };
    if verifying {
        t.log(&t.message.clone());
    } else {
        t.rounds += 1;
        t.log(&format!("第 {} 轮，{}", t.rounds, t.message));
    }
    true
}

fn publish_status(
    status: jchtools_foundation::background_runtime::Status,
    reason: Option<&'static str>,
) {
    jchtools_foundation::background_runtime::publish(
        jchtools_foundation::tool_catalog::CapabilityKey::MeetingBooking,
        status,
        reason,
    );
}

fn run(id: &str, open: impl Fn(String, String) -> Result<Client>) -> Result<bool> {
    let mut session: Option<(String, Client)> = None;
    let mut paused = PausedRound::default();
    let reader = store::connect()?;
    loop {
        let task = store::read(&reader)?;
        if task.id != id || !task.phase.active() {
            return Ok(false);
        }
        use jchtools_foundation::background_runtime::Status;
        if task.phase == Phase::Stopping {
            publish_status(Status::Stopping, None);
        } else {
            publish_status(Status::Ready, None);
        }
        let at = now();
        if task.phase != Phase::Stopping && at < task.start {
            let (user, epoch) = store::identity(&reader)?;
            if task.epoch != epoch || task.account != user || task.auth_blocked {
                session = None;
                publish_status(Status::Ready, Some(store::credential_wait_reason(&task)));
                sleep(POLL);
                continue;
            }
            if session
                .as_ref()
                .is_some_and(|(version, _)| version != &epoch)
            {
                session = None;
            }
            // 限流解除与提交目标之间可能仅有 100 毫秒，不能指望恰在窗口内轮询。
            paused.observe(&task, at);
            if exit_paused() {
                sleep(POLL);
                continue;
            }
            if task.phase == Phase::Running {
                change(id, |t| {
                    store::interrupted(t);
                    Ok(())
                })?;
                continue;
            }
            let wake = task.wake_at().min(task.start);
            if at < wake {
                sleep(POLL.min(Duration::from_millis((wake - at).unsigned_abs())));
                continue;
            }
        }
        let Some(current) = change(id, |t| {
            if stopped(t) || t.epoch != task.epoch {
                return Ok(None);
            }
            if exit_paused() {
                paused.observe(t, now());
                return Ok(None);
            }
            let at = now();
            #[cfg(windows)]
            let cancelled = if at >= t.target() { app_exit::cancelled_pause() } else { None };
            #[cfg(not(windows))]
            let cancelled = None;
            Ok(paused.begin(t, at, cancelled).then(|| t.clone()))
        })?
        else {
            continue;
        };
        publish_status(Status::Working, None);
        if session.is_none() {
            let epoch = &current.epoch;
            let (name, password) = match store::credentials(epoch) {
                Ok(credentials) => credentials,
                Err(e) if e == store::DB => return Err(e),
                Err(e) => {
                    change(id, |t| {
                        if !stopped(t) && t.epoch == *epoch {
                            wait_for_credentials(t, &e);
                        }
                        Ok(())
                    })?;
                    continue;
                }
            };
            match open(name, password) {
                Ok(client) => session = Some((epoch.clone(), client)),
                Err(e) => {
                    change(id, |t| {
                        if !stopped(t) && t.epoch == *epoch {
                            schedule(t, 0, &e);
                        }
                        Ok(())
                    })?;
                    continue;
                }
            }
        }
        let Some((_, client)) = &mut session else {
            continue;
        };
        tracing::info!(
            event = "meeting_round",
            task = id,
            attempt = current.rounds,
            "开始会议预约"
        );
        let event = round(client, &current)?;
        if matches!(event, Outcome::Success) {
            return Ok(true);
        }
        change(id, |t| {
            if !stopped(t) && t.epoch == current.epoch {
                match event {
                    Outcome::Failed(e) if client.login_blocked(e) => {
                        wait_for_credentials(t, e.text());
                    }
                    Outcome::Later(until) => schedule(
                        t,
                        until,
                        if t.pending.is_some() {
                            "等待重新查询预约结果"
                        } else {
                            ""
                        },
                    ),
                    Outcome::Failed(e) => schedule(t, 0, e.text()),
                    _ => schedule(t, 0, "等待恢复预约"),
                }
            }
            Ok(())
        })?;
    }
}

fn maintenance() -> Result<()> {
    let task = store::read(&store::connect()?)?;
    let folder = std::env::current_dir().map_err(|_| "无法定位安装目录")?;
    maintenance_at(&task, &folder)
}

fn maintenance_at(task: &Task, folder: &std::path::Path) -> Result<()> {
    if !task.phase.active() {
        return Ok(());
    }
    let target =
        std::fs::canonicalize(folder.join("JchTools.exe")).map_err(|_| "无法确认目标安装目录")?;
    if std::fs::canonicalize(&task.exe).map_err(|_| "无法核对预约后台路径")? != target {
        return Err("目标目录与预约后台不符".into());
    }
    store::stop(&task.id)?;
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        if let Some(_guard) = store::lease()? {
            return store::modify(|_, t| {
                if t.id == task.id && t.phase == Phase::Stopping {
                    store::interrupted(t);
                }
                Ok(())
            });
        }
        sleep(POLL);
    }
    Err("等待会议预约安全退出超时".into())
}

#[cfg(windows)]
fn listen_exit(id: &str) -> Result<app_exit::ModuleLifetime> {
    let task_id = id.to_owned();
    app_exit::listen_named_module("会议预约", move |phase| {
        exit_request(phase, &task_id, store::connect)
    })
}

#[cfg(not(windows))]
fn listen_exit(_: &str) -> Result<()> {
    Ok(())
}

/// 后台接受显式启动之前先登记退出，启动方收到回执后才提交新任务。
#[cfg(windows)]
pub fn activate(id: &str) -> Result<()> {
    let id = task_argument(Some(id))?.to_owned();
    let lifetime = listen_exit(&id)?;
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    std::thread::Builder::new()
        .name("meeting-booking".into())
        .spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _lifetime = lifetime;
                if let Err(reason) = start_registered(&id) {
                    use jchtools_foundation::background_runtime::Status;
                    publish_status(Status::Failed, Some("会议预约后台未能启动"));
                    tracing::error!(task = %id, reason, "预约后台未能启动");
                }
            });
        })
        .map_err(|error| format!("无法启动会议预约后台：{error}"))?;
    Ok(())
}

pub fn service(argument: Option<&str>) -> Result<()> {
    serve(argument, listen_exit)
}

fn task_argument(argument: Option<&str>) -> Result<&str> {
    argument
        .filter(|s| Uuid::parse_str(s).is_ok())
        .ok_or_else(|| "无效预约任务".into())
}

fn serve<T>(argument: Option<&str>, listen: impl FnOnce(&str) -> Result<T>) -> Result<()> {
    if argument == Some("--stop") {
        return maintenance();
    }
    let id = task_argument(argument)?;
    let _lifetime = listen(id)?;
    start_registered(id)
}

fn start_registered(id: &str) -> Result<()> {
    start_registered_with(id, || sleep(Duration::from_secs(1)))
}

fn start_registered_with(id: &str, mut retry: impl FnMut()) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let guard = loop {
        if let Some(guard) = retry_storage(id, "申请租约", store::lease, &mut retry)? {
            break guard;
        }
        if Instant::now() >= deadline {
            return Err("预约后台已在运行".into());
        }
        sleep(Duration::from_millis(50));
    };
    use jchtools_foundation::background_runtime::Status;
    publish_status(Status::Starting, None);
    // 启动方已提交任务。持有租约重试本地事务，每次重新核对任务身份。
    retry_storage(
        id,
        "确认启动",
        || {
            change(id, |t| {
                if t.launched == 0 || !t.phase.active() {
                    return Err("任务已结束".into());
                }
                t.launched = 0;
                Ok(())
            })
        },
        retry,
    )?;
    run_registered(id, guard)
}

/// 只在统一后台进入常驻时调用，接回本安装已获授权的活动任务。
pub fn recover() -> Result<()> {
    use jchtools_foundation::background_runtime::Status;
    loop {
        match recover_once() {
            Err(reason) if reason == store::DB && !exit_paused() => {
                publish_status(Status::Failed, Some("无法访问预约状态，稍后恢复"));
                tracing::error!(
                    event = "meeting_recovery_storage_retry",
                    reason,
                    "稍后重试恢复预约"
                );
                sleep(Duration::from_secs(1));
            }
            result => return result,
        }
    }
}

fn recover_once() -> Result<()> {
    let Some(reader) = store::recovery_reader()? else {
        return Ok(());
    };
    let saved = store::read(&reader)?;
    if !saved.phase.active() {
        return Ok(());
    }
    let Some(guard) = store::lease()? else {
        return Ok(());
    };
    // 取得租约后重新读取，避免前一次观察与显式启动竞争。
    let current = store::read(&store::connect()?)?;
    if current.id != saved.id || !current.phase.active() {
        return Ok(());
    }
    let running = jchtools_foundation::app_paths::application_directory()?;
    let (recovered, _lifetime) = recover_at(
        &current,
        &running,
        #[cfg(windows)]
        jchtools_foundation::app_paths::installed_directory,
        listen_exit,
    )?;
    if recovered.phase.active() {
        run_registered(&current.id, guard)?;
    }
    Ok(())
}

fn recover_at<T>(
    current: &Task,
    running: &std::path::Path,
    #[cfg(windows)] registered: impl FnOnce() -> Result<Option<std::path::PathBuf>>,
    listen: impl FnOnce(&str) -> Result<T>,
) -> Result<(Task, T)> {
    use jchtools_foundation::{app_identity::DESKTOP_EXE, app_paths::install_root};
    let owner = current.exe.parent().ok_or("无法确认预约所属安装目录")?;
    let resolved = owner.canonicalize().ok();
    let same_root = resolved
        .as_deref()
        .is_some_and(|path| install_root(running) == install_root(path));
    if !same_root {
        #[cfg(windows)]
        let successor = current
            .exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(DESKTOP_EXE))
            && origin::matches(running, owner, registered()?.as_deref())?;
        #[cfg(not(windows))]
        let successor = false;
        if !successor {
            return Err("预约属于其他安装，未恢复".into());
        }
    }
    let lifetime = listen(&current.id)?;
    let recovered = store::modify(|db, task| {
        if task.id != current.id || task.exe != current.exe || !task.phase.active() {
            return Err("任务已更换".into());
        }
        if resolved.as_deref() != Some(running) {
            task.exe = running.join(DESKTOP_EXE);
        }
        store::prepare_recovery(db, task)
    })?;
    Ok((recovered, lifetime))
}

fn retry_storage<T>(
    id: &str,
    stage: &str,
    mut operation: impl FnMut() -> Result<T>,
    mut retry: impl FnMut(),
) -> Result<T> {
    use jchtools_foundation::background_runtime::Status;
    let mut retrying = false;
    loop {
        match operation() {
            Err(reason) if reason == store::DB => {
                publish_status(Status::Failed, Some("无法访问预约状态，稍后恢复"));
                tracing::error!(
                    event = "meeting_storage_retry",
                    task = id,
                    stage,
                    reason,
                    "无法访问预约状态，稍后恢复"
                );
                retrying = true;
                retry();
            }
            result => {
                if retrying {
                    tracing::info!(
                        event = "meeting_storage_retry_finished",
                        task = id,
                        stage,
                        success = result.is_ok(),
                        "预约存储重试结束"
                    );
                }
                return result;
            }
        }
    }
}

fn run_registered(id: &str, guard: std::fs::File) -> Result<()> {
    use jchtools_foundation::background_runtime::Status;
    let _scope = tracing::info_span!("meeting_worker", task_id = id).entered();
    let success = retry_storage(
        id,
        "执行预约",
        || run(id, api::open),
        || sleep(Duration::from_secs(1)),
    )?;
    publish_status(Status::Pending, None);
    drop(guard);
    tracing::info!(event = "meeting_end", task = id, success, "会议预约结束");
    #[cfg(windows)]
    if success {
        crate::windows::notify();
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/worker_lifecycle.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // MB-01/MB-06：凭据不可读取时保留任务等待原账号恢复，不反复发起新一轮。
    #[test]
    fn mb06_unavailable_saved_credentials_wait_for_account() -> Result<()> {
        store::reset_for_test()?;
        let at = 1_893_600_000_000;
        crate::tests::CLOCK.set(Some(at));
        store::modify(|db, t| {
            db.execute(
                "UPDATE meeting_state SET account='sample',epoch='current' WHERE id=1",
                [],
            )
            .map_err(|e| e.to_string())?;
            *t = Task {
                id: "booking".into(),
                account: "sample".into(),
                epoch: "current".into(),
                phase: Phase::Waiting,
                form: crate::Form {
                    interval: 5,
                    ..crate::Form::default()
                },
                next: at,
                start: at + 60_000,
                ..Task::default()
            };
            Ok(())
        })?;
        let db = store::connect()?;
        // 在首次失败状态落盘后停止后台循环，避免等到真实时间或发起下一轮。
        db.execute_batch(
            "CREATE TRIGGER stop_after_credential_failure AFTER UPDATE OF task ON meeting_state
             WHEN json_extract(NEW.task,'$.phase') = 'Waiting'
               OR (json_extract(NEW.task,'$.phase') = 'Running'
                   AND json_extract(NEW.task,'$.auth_blocked'))
             BEGIN
                 UPDATE meeting_state SET task=json_set(NEW.task,'$.phase','Stopping') WHERE id=1;
             END;",
        )
        .map_err(|e| e.to_string())?;
        assert!(!run("booking", |_, _| panic!("缺少凭据时不得打开会话"))?);
        let stopped = store::read(&db)?;
        assert_eq!(stopped.phase, Phase::Stopped);
        assert_eq!(stopped.rounds, 1);
        assert!(stopped.auth_blocked, "凭据不可用，应暂停而非安排下一轮");
        assert!(stopped
            .logs
            .iter()
            .any(|line| line.contains("等待重新保存原账号凭据")));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn tray_exit_leaves_waiting_booking_unchanged_until_stop() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let db = dir.path().join("state.sqlite3");
        let connect = || rusqlite::Connection::open(&db).map_err(|e| e.to_string());
        connect()?
            .execute_batch(include_str!("schema.sql"))
            .map_err(|e| e.to_string())?;
        store::transaction(&mut connect()?, |_, t| {
            t.id = "booking".into();
            t.phase = Phase::Waiting;
            t.next = 123;
            t.form.topic = "原会议主题".into();
            Ok(())
        })?;

        assert_eq!(
            exit_request(ExitPhase::Prepare, "booking", connect)?,
            ["会议预约"]
        );
        exit_request(ExitPhase::Cancel, "booking", connect)?;
        let waiting = store::read(&connect()?)?;
        assert_eq!(waiting.phase, Phase::Waiting);
        assert_eq!(waiting.next, 123);

        exit_request(ExitPhase::Stop, "booking", connect)?;
        exit_request(ExitPhase::Stop, "booking", connect)?;
        let mut stopping = store::read(&connect()?)?;
        assert!(stopped(&mut stopping));
        assert_eq!(stopping.phase, Phase::Stopped);
        assert_eq!(stopping.next, 0);
        assert_eq!(stopping.form.topic, "原会议主题");
        Ok(())
    }

    #[test]
    fn mb07_unconfirmed_submission_survives_stop_without_retry() -> Result<()> {
        let mut t = Task {
            phase: Phase::Running,
            ..Task::default()
        };
        let room = Room {
            id: 17.into(),
            name: "A".into(),
            capacity: 10,
            advance: None,
            limit: None,
        };
        let key = mark(&mut t, &room)?;
        store::request_stop(&mut t);
        settle(&mut t, &key, &Err(Error::Network))?;
        assert_eq!(t.phase, Phase::Stopped);
        assert!(t.pending.is_none());
        assert!(settle(&mut t, &key, &Ok(Booking::Success)).is_err());
        assert_eq!(t.phase, Phase::Stopped);
        assert!(mark(&mut t, &room).is_err());
        Ok(())
    }

    #[test]
    fn mb07_unknown_keeps_submission_active() -> Result<()> {
        for result in [
            Ok(Booking::Unknown),
            Err(Error::Network),
            Err(Error::Protocol),
            Err(Error::Redirect),
        ] {
            let mut t = Task {
                phase: Phase::Running,
                start: i64::MAX,
                pending: Some("k".into()),
                ..Task::default()
            };
            settle(&mut t, "k", &result)?;
            assert_eq!(t.phase, Phase::Running);
            assert_eq!(t.pending.as_deref(), Some("k"));
        }
        Ok(())
    }
    #[test]
    fn mb07_late_success_settles_only_original_submission() -> Result<()> {
        let mut t = Task {
            phase: Phase::Running,
            ..Task::default()
        };
        let room = Room {
            id: 17.into(),
            name: "A".into(),
            capacity: 10,
            advance: None,
            limit: None,
        };
        let key = mark(&mut t, &room)?;
        store::request_stop(&mut t);
        assert!(mark(&mut t, &room).is_err());
        assert!(settle(&mut t, "other", &Ok(Booking::Success)).is_err());
        settle(&mut t, &key, &Ok(Booking::Success))?;
        assert_eq!(t.phase, Phase::Success);
        assert!(settle(&mut t, &key, &Ok(Booking::Success)).is_err());
        Ok(())
    }

    #[test]
    fn settle_all_decisions() -> Result<()> {
        crate::tests::CLOCK.set(Some(1_893_481_200_000));
        let room = Room {
            id: 17.into(),
            name: "A".into(),
            capacity: 10,
            advance: None,
            limit: None,
        };
        let mut marked = Task {
            phase: Phase::Running,
            start: 1_893_481_200_000 + 3_600_000,
            ..Task::default()
        };
        let key = mark(&mut marked, &room)?;
        assert_eq!(marked.room_id, "17");
        assert_eq!(marked.room, "A (17)");
        assert_eq!(marked.message, "正在预约");
        assert_eq!(marked.next, 0);
        assert!(uuid::Uuid::parse_str(&key).is_ok());
        assert!(mark(&mut marked, &room).is_err());
        let mut waiting = Task {
            phase: Phase::Waiting,
            ..Task::default()
        };
        assert!(mark(&mut waiting, &room).is_err());

        let cases: Vec<(api::Reply<Booking>, Phase)> = vec![
            (Ok(Booking::Success), Phase::Success),
            (Ok(Booking::Rejected("no room".into())), Phase::Running),
            (Ok(Booking::Refresh), Phase::Running),
            (Ok(Booking::Limited(123)), Phase::Running),
            (Err(Error::Auth), Phase::Running),
            (Err(Error::Cancelled), Phase::Running),
        ];
        for (result, phase) in cases {
            let mut t = Task {
                phase: Phase::Running,
                start: 1_893_481_200_000 + 3_600_000,
                pending: Some("k".into()),
                room: "A (17)".into(),
                ..Task::default()
            };
            settle(&mut t, "k", &result)?;
            assert_eq!(t.phase, phase, "{phase:?}");
            assert_eq!(t.pending, None, "{phase:?}");
        }
        let mut rejected = Task {
            phase: Phase::Running,
            start: 1_893_481_200_000 + 3_600_000,
            pending: Some("k".into()),
            room: "A (17)".into(),
            ..Task::default()
        };
        settle(&mut rejected, "k", &Ok(Booking::Rejected("full".into())))?;
        assert!(rejected.logs.iter().any(|line| line.contains("full")));
        Ok(())
    }

    #[test]
    fn stopped_and_failure_mapping() {
        crate::tests::CLOCK.set(Some(1_893_481_200_000));
        let mut idle = Task::default();
        assert!(stopped(&mut idle));
        assert_eq!(idle.phase, Phase::Idle);
        let mut stopping = Task {
            phase: Phase::Stopping,
            pending: Some("k".into()),
            ..Task::default()
        };
        assert!(stopped(&mut stopping));
        assert_eq!(stopping.phase, Phase::Stopped);
        assert_eq!(stopping.pending, None);
        let mut expired = Task {
            phase: Phase::Running,
            start: 1_893_481_200_000,
            ..Task::default()
        };
        assert!(stopped(&mut expired));
        assert_eq!(expired.phase, Phase::Expired);
        let mut waiting = Task {
            phase: Phase::Waiting,
            start: 1_893_481_200_000 + 60_000,
            ..Task::default()
        };
        assert!(!stopped(&mut waiting));
        assert_eq!(waiting.phase, Phase::Waiting);

        assert!(matches!(failure(Error::Network), Outcome::Later(0)));
        assert!(matches!(failure(Error::Rate(9)), Outcome::Later(9)));
        assert!(matches!(failure(Error::Cancelled), Outcome::Stop));
        for error in [
            Error::Auth,
            Error::Protocol,
            Error::Redirect,
            Error::Expired,
            Error::PendingApproval,
        ] {
            assert!(
                matches!(failure(error), Outcome::Failed(e) if e == error),
                "{error:?}"
            );
        }
        #[cfg(windows)]
        assert!(matches!(
            failure(Error::Certificate),
            Outcome::Failed(Error::Certificate)
        ));
    }

    #[test]
    fn matching_result_is_saved_after_migration_storage_failure_crosses_deadline() -> Result<()> {
        let mut task = crate::tests::running_task()?;
        task.pending = Some("original".into());
        task.room = "U8-A (17)".into();
        change(&task.id, |saved| {
            *saved = task.clone();
            Ok(())
        })?;
        let marker = store::root()?.join("data/meeting-booking/.migration");
        let original = std::fs::read(&marker).map_err(|e| e.to_string())?;
        std::fs::write(&marker, "unavailable").map_err(|e| e.to_string())?;
        let mut restored = false;
        let outcome = persist_with(
            &task.id,
            |t| Ok(complete_verification(t, &task, "original", true)),
            || {
                assert!(!std::mem::replace(&mut restored, true));
                crate::tests::set_clock(task.start);
                assert_eq!(std::fs::write(&marker, &original).ok(), Some(()));
            },
        )?;
        assert!(restored);
        assert!(matches!(outcome, Outcome::Success));
        let saved = store::snapshot()?;
        assert_eq!(saved.phase, Phase::Success);
        assert!(saved.summary().contains("查询确认预约成功"));
        assert!(saved.pending.is_none());
        Ok(())
    }

    #[test]
    fn verification_rate_limit_survives_a_failed_status_write() -> Result<()> {
        let mut task = crate::tests::running_task()?;
        task.pending = Some("original".into());
        task.message = "正在查询预约结果".into();
        change(&task.id, |saved| {
            *saved = task.clone();
            Ok(())
        })?;
        let db = store::connect()?;
        db.execute_batch(
            "CREATE TRIGGER disk_full BEFORE UPDATE OF task ON meeting_state
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .map_err(|e| e.to_string())?;
        let until = crate::now() + 360_000;
        let mut restored = false;
        persist_with(
            &task.id,
            |t| {
                remember_failure(t, "核实限流", Error::Rate(until));
                Ok(())
            },
            || {
                assert!(!std::mem::replace(&mut restored, true));
                assert!(store::snapshot_with(|| true)
                    .is_ok_and(|view| view.summary().contains("正在补存预约结果")));
                assert!(store::snapshot()
                    .is_ok_and(|view| view.summary().contains("正在查询预约结果")));
                assert_eq!(db.execute_batch("DROP TRIGGER disk_full").ok(), Some(()));
            },
        )?;
        assert!(restored);
        let mut resumed = store::read(&db)?;
        assert_eq!(resumed.pending.as_deref(), Some("original"));
        assert_eq!(resumed.limited_until, until);
        store::interrupted(&mut resumed);
        assert!(resumed.wake_at() >= until);
        Ok(())
    }

    #[test]
    fn change_log_persist_and_wait_helpers() -> Result<()> {
        store::reset_for_test()?;
        crate::tests::CLOCK.set(Some(1_893_481_200_000));
        store::modify(|_, t| {
            *t = Task {
                id: "job".into(),
                phase: Phase::Running,
                start: 1_893_481_200_000 + 3_600_000,
                form: crate::Form {
                    interval: 5,
                    minutes: true,
                    ..crate::Form::default()
                },
                ..Task::default()
            };
            Ok(())
        })?;
        assert_eq!(change("other", |_| Ok(())), Err("任务已更换".to_string()));
        log("job", "hello")?;
        assert!(store::read(&store::connect()?)?.logs[0].ends_with("hello"));
        assert!(log("other", "nope").is_err());
        persist("job", |t| {
            t.message = "persisted".into();
            Ok(())
        })?;
        assert_eq!(store::read(&store::connect()?)?.message, "persisted");
        let mut called = false;
        assert_eq!(
            persist("other", |_| {
                called = true;
                Ok(())
            }),
            Err("任务已更换".to_string())
        );
        assert!(!called);

        let mut t = Task {
            start: 1_893_481_200_000 + 86_400_000,
            form: crate::Form {
                interval: 5,
                minutes: true,
                ..crate::Form::default()
            },
            ..Task::default()
        };
        wait_for_credentials(&mut t, "登录未通过");
        assert!(t.auth_blocked);
        assert!(t.message.contains("等待重新保存原账号凭据"));
        schedule(&mut t, 0, "");
        assert_eq!(t.phase, Phase::Waiting);
        assert!(t.message.starts_with("计划提交"), "{}", t.message);
        schedule(&mut t, 0, "重试");
        assert!(t.message.starts_with("重试 · 计划提交"), "{}", t.message);
        Ok(())
    }

    #[test]
    fn may_request_wait_and_submission_ready() -> Result<()> {
        store::reset_for_test()?;
        let base = 1_893_481_200_000_i64;
        crate::tests::CLOCK.set(Some(base));
        let t = Task {
            id: "job".into(),
            phase: Phase::Running,
            account: "sample".into(),
            start: base + 3_600_000,
            form: crate::Form {
                interval: 5,
                minutes: true,
                ..crate::Form::default()
            },
            ..Task::default()
        };
        store::modify(|db, current| {
            db.execute(
                "UPDATE meeting_state SET account='sample',epoch='' WHERE id=1",
                [],
            )
            .map_err(|e| e.to_string())?;
            *current = t.clone();
            Ok(())
        })?;
        assert!(may_request(&t)?);
        assert!(wait(&t, base + 10_000)?);
        assert_eq!(crate::tests::CLOCK.get(), Some(base + 10_000));

        crate::tests::CLOCK.set(Some(base));
        let mut stale = t.clone();
        stale.next = base;
        crate::tests::CLOCK.set(Some(base + 300_000));
        assert!(!SubmissionWindow::new(&stale).wait_ready()?);
        crate::tests::CLOCK.set(Some(base + 100));
        assert!(SubmissionWindow::new(&stale).wait_ready()?);

        let mut fresh = t.clone();
        fresh.next = 0;
        fresh.anchor = 0;
        crate::tests::CLOCK.set(Some(base));
        assert!(SubmissionWindow::new(&fresh).wait_ready()?);
        assert_eq!(crate::tests::CLOCK.get(), Some(base + 100));

        store::modify(|_, current| {
            current.phase = Phase::Waiting;
            Ok(())
        })?;
        assert!(!may_request(&t)?);
        assert!(!wait(&t, base + 60_000)?);
        Ok(())
    }

    #[test]
    fn verify_stops_on_stored_mismatch_without_requests() -> Result<()> {
        store::reset_for_test()?;
        let base = 1_893_481_200_000_i64;
        crate::tests::CLOCK.set(Some(base));
        let stored = Task {
            id: "job".into(),
            phase: Phase::Running,
            account: "sample".into(),
            start: base + 3_600_000,
            pending: Some("dbkey".into()),
            ..Task::default()
        };
        store::modify(|_, current| {
            *current = stored.clone();
            Ok(())
        })?;
        let calls = crate::tests::Calls::default();
        let mut client = crate::tests::session(vec![], &calls);

        let mut param = stored.clone();
        param.pending = Some("other".into());
        assert!(matches!(
            verify(&mut client, &param, "other")?,
            Outcome::Stop
        ));

        let mut param = stored.clone();
        param.id = "other-task".into();
        assert!(matches!(
            verify(&mut client, &param, "dbkey")?,
            Outcome::Stop
        ));

        store::modify(|_, current| {
            current.phase = Phase::Waiting;
            Ok(())
        })?;
        assert!(matches!(
            verify(&mut client, &stored, "dbkey")?,
            Outcome::Stop
        ));
        assert!(calls.borrow().is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn tray_exit_cannot_report_idle_before_registered_start_commits() -> Result<()> {
        crate::tests::fresh();
        let mut db = store::connect()?;
        let pending = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        pending
            .execute(
                "UPDATE meeting_state SET task=?1 WHERE id=1",
                [serde_json::to_string(&Task {
                    id: "booking".into(),
                    phase: Phase::Waiting,
                    ..Task::default()
                })
                .map_err(|e| e.to_string())?],
            )
            .map_err(|e| e.to_string())?;
        let connect = || {
            let reader = store::connect()?;
            reader
                .busy_timeout(Duration::ZERO)
                .map_err(|e| e.to_string())?;
            Ok(reader)
        };
        assert_eq!(
            exit_request(ExitPhase::Prepare, "booking", connect),
            Err(store::DB.into())
        );
        pending.commit().map_err(|e| e.to_string())?;
        assert_eq!(
            exit_request(ExitPhase::Prepare, "booking", connect)?,
            ["会议预约"]
        );
        exit_request(ExitPhase::Stop, "booking", connect)?;
        assert_eq!(store::snapshot()?.phase, Phase::Stopping);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn tray_exit_ignores_idle_and_other_tasks() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let db_path = dir.path().join("state.sqlite3");
        let connect = || rusqlite::Connection::open(&db_path).map_err(|e| e.to_string());
        connect()?
            .execute_batch(include_str!("schema.sql"))
            .map_err(|e| e.to_string())?;
        store::transaction(&mut connect()?, |_, t| {
            t.id = "booking".into();
            t.phase = Phase::Idle;
            t.next = 123;
            Ok(())
        })?;
        assert_eq!(
            exit_request(ExitPhase::Prepare, "booking", connect)?,
            Vec::<String>::new()
        );
        store::transaction(&mut connect()?, |_, t| {
            t.phase = Phase::Waiting;
            Ok(())
        })?;
        assert_eq!(
            exit_request(ExitPhase::Prepare, "other", connect)?,
            Vec::<String>::new()
        );
        exit_request(ExitPhase::Stop, "other", connect)?;
        let kept = store::read(&connect()?)?;
        assert_eq!(kept.phase, Phase::Waiting);
        assert_eq!(kept.next, 123);
        Ok(())
    }
}
