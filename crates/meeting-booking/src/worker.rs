//! 每次启动只处理指定任务。处理网络请求时不持有数据库写锁。
use crate::{
    api::{self, Booking, Client, Error},
    now, store, Phase, Result, Room, Task,
};
#[cfg(windows)]
use jchtools_foundation::app_exit::{self, Phase as ExitPhase};
use std::{
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;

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
            let task = store::read(&connect()?)?;
            if task.id == id && task.phase.active() {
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
        t.finish(Phase::Stopped, "已停止");
        return true;
    }
    if now() >= t.start {
        t.finish(Phase::Expired, "已到会议开始时间");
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
        Ok(Booking::Limited(_)) => t.log("预约请求被限流"),
        Err(_) => {}
    }
    t.pending = None;
    Ok(())
}

// 写入失败只重试本地事务，绝不重放网络提交。
fn persist(id: &str, mut update: impl FnMut(&mut Task) -> Result<()>) -> Result<()> {
    loop {
        match change(id, &mut update) {
            Err(e) if e == store::DB => {
                tracing::error!(
                    event = "meeting_settle_failed",
                    decision = "retry_save",
                    "存储异常，正在重试保存预约结果"
                );
                sleep(Duration::from_secs(1));
            }
            result => return result,
        }
    }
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
        let result = client.booked(&current, &cancel);
        if cancel() {
            return Ok(Outcome::Stop);
        }
        let found = match result {
            Ok(found) => found,
            Err(e) => {
                log(
                    id,
                    &format!(
                        "查询预约结果失败 · {} {} · 下轮重新查询",
                        client.last_status,
                        e.text()
                    ),
                )?;
                return Ok(failure(e));
            }
        };
        if !found && !retry {
            change(id, |t| {
                if t.phase == Phase::Running && t.epoch == task.epoch {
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
        let mut outcome = Outcome::Stop;
        persist(id, |t| {
            outcome = Outcome::Stop;
            if stopped(t) || t.epoch != task.epoch || t.pending.as_deref() != Some(key) {
                return Ok(());
            }
            t.pending = None;
            if found {
                t.finish(Phase::Success, "查询确认预约成功");
                outcome = Outcome::Success;
            } else {
                t.log(&format!("{} · 两次查询均未订到，继续尝试", t.room));
                t.message = "正在预约".into();
                outcome = Outcome::Next;
            }
            Ok(())
        })?;
        return Ok(outcome);
    }
    Ok(Outcome::Later(0))
}

// 登记前和交给传输层前均检查，避免回拨、休眠或本地写入延迟造成误发。
fn submission_ready(t: &Task) -> Result<bool> {
    loop {
        if !may_request(t)? {
            return Ok(false);
        }
        let at = now();
        let period = t.form.period();
        let target = if t.next != 0 {
            if at >= t.next.saturating_add(period) {
                return Ok(false);
            }
            t.target()
        } else {
            // 主动首轮或中断恢复：仅保护当前对齐边界。
            at - (at - t.anchor).rem_euclid(period) + 100
        };
        if at >= target {
            return Ok(true);
        }
        if !wait(t, target)? {
            return Ok(false);
        }
    }
}

fn try_room(client: &mut Client, t: &Task, room: &Room) -> Result<Outcome> {
    let chain = jchtools_foundation::logging::new_operation_id();
    let _scope =
        tracing::info_span!("booking_chain", operation_id = %chain, task_id = %t.id).entered();
    let mut attempt = 0u32;
    let mut refreshed = false;
    let mut retried = false;
    let id = &t.id;
    let cancel = || !may_request(t).unwrap_or(false);
    loop {
        if !submission_ready(t)? {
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
        let response = client.book(room, t, &|| {
            if !submission_ready(t).unwrap_or(false) {
                return true;
            }
            let sent_at = now();
            let target = (t.next != 0).then(|| t.target());
            tracing::info!(
                event = "meeting_submit_time",
                target_ms = target,
                sent_ms = sent_at,
                delay_ms = target.map(|ms| sent_at - ms),
                "发起预约提交"
            );
            false
        });
        persist(id, |current| {
            if !client.last_status.is_empty() {
                current.log(&format!("预约响应 · {}", client.last_status));
            }
            if let Err(e) = response {
                current.log(&format!("预约请求 · {}", e.text()));
            }
            settle(current, &key, &response)
        })?;
        let decision = match &response {
            Ok(Booking::Success) => "success",
            Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
                "query_result"
            }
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
            Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
                return verify(client, t, &key)
            }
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
                    return Ok(failure(e));
                }
            }
            Err(e) => return Ok(failure(e)),
        }
    }
}

pub(crate) fn round(client: &mut Client, t: &Task) -> Result<Outcome> {
    let id = &t.id;
    if let Some(key) = &t.pending {
        match verify(client, t, key)? {
            Outcome::Next => {}
            other => return Ok(other),
        }
    }
    let mut rooms = match client.search(&t.form.keyword, t.form.capacity, &|| {
        !may_request(t).unwrap_or(false)
    }) {
        Ok(list) => list,
        Err(e) => {
            log(
                id,
                &format!("查询会议室失败 · {} {}", client.last_status, e.text()),
            )?;
            return Ok(failure(e));
        }
    };
    if t.pending.is_some() {
        rooms.retain(|r| r.key() != t.room_id);
    }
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
    for room in rooms {
        if room.limit.is_some_and(|m| t.duration.unsigned_abs() > m) {
            if !may_request(t)? {
                return Ok(Outcome::Stop);
            }
            log(id, &format!("{} · 超过最长预约时长", room.name))?;
            continue;
        }
        match try_room(client, t, &room)? {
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

pub(crate) fn begin(t: &mut Task, at: i64) -> bool {
    if at < t.wake_at() || at >= t.start {
        return false;
    }
    if t.pending.is_none() && !t.immediate() && at - t.next >= t.form.period().min(2000) {
        t.schedule(at, 0);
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

fn publish_status(status: jchtools_foundation::background_runtime::Status, reason: Option<&'static str>) {
    jchtools_foundation::background_runtime::publish(
        jchtools_foundation::tool_catalog::CapabilityKey::MeetingBooking, status, reason,
    );
}

fn run(id: &str, open: impl Fn(String, String) -> Result<Client>) -> Result<bool> {
    let mut session: Option<(String, Client)> = None;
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
            if exit_paused() {
                sleep(POLL);
                continue;
            }
            let (user, epoch) = store::identity(&reader)?;
            if task.epoch != epoch || task.account != user || task.auth_blocked {
                session = None;
                publish_status(Status::Ready, Some("等待原预约账号或凭据恢复"));
                sleep(POLL);
                continue;
            }
            if session
                .as_ref()
                .is_some_and(|(version, _)| version != &epoch)
            {
                session = None;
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
            if stopped(t) || t.epoch != task.epoch || exit_paused() {
                return Ok(None);
            }
            Ok(begin(t, now()).then(|| t.clone()))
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

pub fn service(argument: Option<&str>) -> Result<()> {
    #[cfg(windows)]
    return serve(argument, |id| {
        let task_id = id.to_owned();
        app_exit::listen_module(move |phase| exit_request(phase, &task_id, store::connect))
    });
    #[cfg(not(windows))]
    return serve(argument, |_| Ok(()));
}

fn serve<T>(argument: Option<&str>, listen: impl FnOnce(&str) -> Result<T>) -> Result<()> {
    if argument == Some("--stop") {
        return maintenance();
    }
    let id = argument
        .filter(|s| Uuid::parse_str(s).is_ok())
        .ok_or("无效预约任务")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let guard = loop {
        if let Some(guard) = store::lease()? {
            break guard;
        }
        if Instant::now() >= deadline {
            return Err("预约后台已在运行".into());
        }
        sleep(Duration::from_millis(50));
    };
    use jchtools_foundation::background_runtime::Status;
    let _lifetime = listen(id)?;
    publish_status(Status::Starting, None);
    change(id, |t| {
        if t.launched == 0 || !t.phase.active() {
            return Err("任务已结束".into());
        }
        t.launched = 0;
        Ok(())
    })?;
    let success = loop {
        match run(id, api::open) {
            Ok(success) => break success,
            Err(reason) if reason == store::DB => {
                tracing::error!(
                    event = "meeting_storage_retry",
                    task = id,
                    "无法访问预约状态，稍后恢复"
                );
                sleep(Duration::from_secs(1));
            }
            Err(reason) => return Err(reason),
        }
    };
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
        assert!(!submission_ready(&stale)?);
        crate::tests::CLOCK.set(Some(base + 100));
        assert!(submission_ready(&stale)?);

        let mut fresh = t.clone();
        fresh.next = 0;
        fresh.anchor = 0;
        crate::tests::CLOCK.set(Some(base));
        assert!(submission_ready(&fresh)?);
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
