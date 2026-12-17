//! 每次启动只处理指定任务。处理网络请求时不持有数据库写锁。
use crate::{
    api::{self, Booking, Client, Error},
    now, store, Phase, Result, Room, Task,
};
use std::{
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(250);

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
fn wait(id: &str, until: i64) -> Result<bool> {
    loop {
        if !store::running(id)? {
            return Ok(false);
        }
        let left = until.saturating_sub(now());
        if left <= 0 {
            return Ok(true);
        }
        sleep(POLL.min(Duration::from_millis(left.unsigned_abs())));
    }
}

enum Outcome {
    Next,
    Later(i64),
    Stop,
    Failed(Error),
    Success,
    Review,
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
    t.room = format!("{} ({})", room.name, room.key());
    t.pending = Some(key.clone());
    t.log(&format!("尝试预约 {}", room.name));
    Ok(key)
}

fn settle(t: &mut Task, key: &str, result: &api::Reply<Booking>) -> Result<()> {
    if t.pending.as_deref() != Some(key) {
        return Err("提交标识已变化".into());
    }
    match result {
        Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
            t.finish(Phase::Review, "预约结果待核对");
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

fn try_room(client: &mut Client, t: &Task, room: &Room) -> Result<Outcome> {
    let chain = jchtools_foundation::logging::new_operation_id();
    let _scope =
        tracing::info_span!("booking_chain", operation_id = %chain, task_id = %t.id).entered();
    let mut attempt = 0u32;
    let mut refreshed = false;
    let mut retried = false;
    let id = &t.id;
    let cancel = || !store::running(id).unwrap_or(false);
    loop {
        let Some(key) = change(id, |current| {
            if stopped(current) {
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
        let response = client.book(room, t, &cancel);
        change(id, |current| settle(current, &key, &response)).inspect_err(|_| {
            tracing::error!(
                event = "meeting_settle_failed",
                stage = "persist",
                decision = "stop",
                "无法保存预约响应，不再自动重试"
            );
        })?;
        let decision = match &response {
            Ok(Booking::Success) => "success",
            Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
                "manual_review"
            }
            Ok(Booking::Rejected(_)) => "next_room",
            Ok(Booking::Limited(_)) if retried => "next_round",
            Ok(Booking::Limited(_)) => "wait_then_retry",
            Ok(Booking::Refresh) if !refreshed => "refresh_then_retry",
            _ => "stop_attempt",
        };
        tracing::info!(
            event = "meeting_booking_decision",
            decision,
            "已保存预约结果及后续处理决定"
        );
        match response {
            Ok(Booking::Success) => return Ok(Outcome::Success),
            Ok(Booking::Unknown) | Err(Error::Network | Error::Protocol | Error::Redirect) => {
                return Ok(Outcome::Review)
            }
            Ok(Booking::Rejected(_)) => return Ok(Outcome::Next),
            Ok(Booking::Limited(until)) => {
                if retried {
                    return Ok(Outcome::Later(until));
                }
                retried = true;
                if !wait(id, until)? {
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

fn round(client: &mut Client, t: &Task) -> Result<Outcome> {
    let id = &t.id;
    let mut rooms = match client.search(&t.form.keyword, t.form.capacity, &|| {
        !store::running(id).unwrap_or(false)
    }) {
        Ok(list) => list,
        Err(e) => {
            log(id, e.text())?;
            return Ok(failure(e));
        }
    };
    if let Some(keys) = &t.form.selection {
        rooms.retain(|r| keys.contains(&r.key()));
    }
    log(
        id,
        &format!("第 {} 轮，匹配 {} 间会议室", t.rounds, rooms.len()),
    )?;
    for room in rooms {
        if !store::running(id)? {
            return Ok(Outcome::Stop);
        }
        if room.limit.is_some_and(|m| t.duration.unsigned_abs() > m) {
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

fn run(id: &str) -> Result<bool> {
    let epoch = change(id, |t| {
        if t.launched == 0 || !t.phase.active() {
            return Err("任务已结束".into());
        }
        t.launched = 0;
        Ok(t.epoch.clone())
    })?;
    let (user, password) = store::credentials(&epoch)?;
    let mut client = api::open(user, password)?;
    let reader = store::connect()?;
    loop {
        let task = store::read(&reader)?;
        if task.id != id || !task.phase.active() {
            return Ok(false);
        }
        let at = now();
        if task.phase == Phase::Waiting && at < task.start && at < task.next {
            sleep(POLL.min(Duration::from_millis(
                (task.next.min(task.start) - at).unsigned_abs(),
            )));
            continue;
        }
        let Some(current) = change(id, |t| {
            if stopped(t) {
                return Ok(None);
            }
            let at = now();
            if at < t.next {
                return Ok(None);
            }
            // 忙碌或休眠时错过的时刻不补跑。启动即尝试只处理一次。
            if at - t.next >= t.form.period().min(2000) && !(t.rounds == 0 && t.form.immediate) {
                t.schedule(at, 0);
                return Ok(None);
            }
            t.phase = Phase::Running;
            t.last = at;
            t.next = 0;
            t.rounds += 1;
            t.message = "正在预约".into();
            t.log(&format!("第 {} 轮，开始查询", t.rounds));
            Ok(Some(t.clone()))
        })?
        else {
            continue;
        };
        tracing::info!(
            event = "meeting_round",
            task = id,
            attempt = current.rounds,
            "开始会议预约"
        );
        match round(&mut client, &current)? {
            Outcome::Success => return Ok(true),
            Outcome::Review => return Ok(false),
            event => change(id, |t| {
                if !stopped(t) {
                    match event {
                        Outcome::Later(until) => {
                            t.schedule(now(), until);
                            t.log(&t.message.clone());
                        }
                        Outcome::Failed(e) => t.finish(Phase::Failed, e.text()),
                        _ => t.finish(Phase::Stopped, "已停止"),
                    }
                }
                Ok(())
            })?,
        }
    }
}

fn maintenance() -> Result<()> {
    let task = store::snapshot()?;
    let folder = std::env::current_dir().map_err(|_| "无法定位安装目录")?;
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
        let t = store::snapshot()?;
        if t.id != task.id || (!t.phase.active() && store::lease()?.is_some()) {
            return Ok(());
        }
        sleep(POLL);
    }
    Err("等待会议预约安全退出超时".into())
}

pub fn service(argument: Option<&str>) -> Result<()> {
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
    let result = run(id);
    if let Err(reason) = &result {
        change(id, |t| {
            if t.phase.active() {
                if t.pending.is_some() {
                    store::interrupted(t);
                } else if !stopped(t) {
                    t.finish(Phase::Failed, reason);
                }
            }
            Ok(())
        })?;
    }
    drop(guard);
    let success = result?;
    tracing::info!(event = "meeting_end", task = id, success, "会议预约结束");
    #[cfg(windows)]
    if success {
        crate::windows::notify();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
