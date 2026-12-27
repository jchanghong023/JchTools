//! 会议预约。网络会话仅存在于测试登录、查询或独立预约后台的工作线程。
mod api;
mod cookies;
mod store;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;
mod worker;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
pub use store::{account, clear_logs, configure, snapshot, start, stop};
pub use worker::{recover, service};
#[cfg(windows)]
pub use worker::activate;

pub type Result<T> = std::result::Result<T, String>;
pub fn now() -> i64 {
    #[cfg(test)]
    if let Some(at) = tests::CLOCK.get() {
        return at;
    }
    Utc::now().timestamp_millis()
}
fn local(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default() + Duration::hours(8)
}
pub fn tomorrow() -> NaiveDate {
    (local(now()) + Duration::days(1)).date_naive()
}
pub fn time(ms: i64) -> String {
    local(ms).format("%m/%d %H:%M:%S").to_string()
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Form {
    pub keyword: String,
    pub capacity: u32,
    pub date: String,
    pub from: String,
    pub to: String,
    pub topic: String,
    pub interval: u32,
    pub minutes: bool,
    pub immediate: bool,
    pub selection: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub selection_names: BTreeMap<String, String>,
}

fn clock(s: &str) -> Option<NaiveTime> {
    let s = s.trim();
    let (h, m) = s.split_once(':').unwrap_or((s, "0"));
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)
}

#[derive(Debug, Default)]
pub struct ScheduleErrors {
    pub date: &'static str,
    pub start_time: &'static str,
    pub end_time: &'static str,
}

#[derive(Debug)]
pub enum StartError {
    Schedule(ScheduleErrors),
    Operation(String),
}

impl From<String> for StartError {
    fn from(error: String) -> Self {
        Self::Operation(error)
    }
}

impl From<&str> for StartError {
    fn from(error: &str) -> Self {
        Self::Operation(error.into())
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Schedule(errors) => f.write_str(
                [errors.date, errors.start_time, errors.end_time]
                    .into_iter()
                    .find(|reason| !reason.is_empty())
                    .unwrap_or_default(),
            ),
            Self::Operation(error) => f.write_str(error),
        }
    }
}

impl From<StartError> for String {
    fn from(error: StartError) -> Self {
        match error {
            StartError::Operation(error) => error,
            StartError::Schedule(_) => error.to_string(),
        }
    }
}

fn schedule(
    date: &str,
    from: &str,
    to: &str,
    at: i64,
) -> std::result::Result<(NaiveDate, NaiveTime, NaiveTime, i64), ScheduleErrors> {
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok();
    let begin = clock(from);
    let end = clock(to);
    let start = date
        .zip(begin)
        .map(|(d, b)| d.and_time(b).and_utc().timestamp_millis() - 28_800_000);
    let mut errors = ScheduleErrors::default();
    if date.is_none() {
        errors.date = "会议日期无效";
    }
    if begin.is_none() {
        errors.start_time = "开始时间请填写小时或 HH:mm";
    } else if start.is_some_and(|ms| ms <= at) {
        errors.start_time = "会议开始时间已到，请重新选择";
    }
    if end.is_none() {
        errors.end_time = "结束时间请填写小时或 HH:mm";
    } else if begin.zip(end).is_some_and(|(b, e)| b >= e) {
        errors.end_time = "结束时间须晚于当天的开始时间";
    }
    match (date, begin, end, start) {
        (Some(d), Some(b), Some(e), Some(ms))
            if errors.start_time.is_empty() && errors.end_time.is_empty() =>
        {
            Ok((d, b, e, ms))
        }
        _ => Err(errors),
    }
}

pub fn schedule_errors(date: &str, from: &str, to: &str, at: i64) -> ScheduleErrors {
    schedule(date, from, to, at).err().unwrap_or_default()
}

impl Form {
    fn prepare(&mut self, at: i64) -> std::result::Result<(i64, i64), StartError> {
        self.keyword = self.keyword.trim().to_owned();
        if self.keyword.is_empty() {
            return Err("请填写会议地点".into());
        }
        if self.capacity == 0 {
            return Err("最少人数须为正整数".into());
        }
        if self.interval == 0 {
            return Err("轮询间隔须为正整数".into());
        }
        if self.selection.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err("请至少选择一间会议室".into());
        }
        let (date, begin, end, start) =
            schedule(&self.date, &self.from, &self.to, at).map_err(StartError::Schedule)?;
        self.from = begin.format("%H:%M").to_string();
        self.to = end.format("%H:%M").to_string();
        if self.topic.trim().is_empty() {
            self.topic = format!("{} {}-{} 预定", date.format("%-m/%-d"), self.from, self.to);
        }
        Ok((
            start,
            i64::from(end.num_seconds_from_midnight() - begin.num_seconds_from_midnight()) / 60,
        ))
    }
    fn period(&self) -> i64 {
        i64::from(self.interval) * if self.minutes { 60_000 } else { 1000 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Room {
    pub id: Value,
    pub name: String,
    pub capacity: u64,
    pub advance: Option<u64>,
    pub limit: Option<u64>,
}
impl Room {
    pub fn key(&self) -> String {
        self.id
            .as_str()
            .map_or_else(|| self.id.to_string(), str::to_owned)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Phase {
    #[default]
    Idle,
    Waiting,
    Running,
    Stopping,
    Stopped,
    Expired,
    Failed,
    Review,
    Success,
    Confirmed,
    Rejected,
}
impl Phase {
    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Running | Self::Stopping | Self::Review
        )
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub phase: Phase,
    pub form: Form,
    pub next: i64,
    pub rounds: u64,
    pub message: String,
    pub room: String,
    pub owner: String,
    pub logs: std::collections::VecDeque<String>,
    start: i64,
    duration: i64,
    anchor: i64,
    last: i64,
    #[serde(default)]
    limited_until: i64,
    pending: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unconfirmed: Option<String>,
    launched: i64,
    epoch: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    room_id: String,
    #[serde(default)]
    auth_blocked: bool,
    exe: std::path::PathBuf,
}
impl Task {
    fn log(&mut self, s: &str) {
        self.logs.push_front(format!(
            "{}  {}",
            time(now()),
            s.replace(['\r', '\n'], " ")
                .chars()
                .take(400)
                .collect::<String>()
        ));
        self.logs.truncate(300);
    }
    fn finish(&mut self, phase: Phase, msg: &str) {
        self.pending = None;
        self.phase = phase;
        self.next = 0;
        self.message = msg.into();
        self.log(msg);
    }
    fn finish_stopping(&mut self, phase: Phase, reason: &str) {
        self.unconfirmed = self.pending.take();
        if self.unconfirmed.is_some() {
            self.finish(phase, &format!("{reason} · {} · 预约结果未确认", self.room));
        } else {
            self.finish(phase, reason);
        }
    }

    fn boundary_at(&self, at: i64) -> i64 {
        at - (at - self.anchor).rem_euclid(self.form.period())
    }

    fn immediate(&self) -> bool {
        self.form.immediate && self.rounds == 0
    }

    fn target(&self) -> i64 {
        self.next.saturating_add(100)
    }

    fn wake_at(&self) -> i64 {
        if self.immediate() || self.pending.is_some() {
            return self.next.max(self.limited_until);
        }
        if self.target() >= self.start {
            return self.start;
        }
        (self.next - (self.form.period() / 2).min(5000)).max(self.limited_until)
    }

    fn target_text(&self) -> String {
        local(self.target())
            .format("%m/%d %H:%M:%S%.3f")
            .to_string()
    }

    fn remember_limit(&mut self, until: i64) {
        self.limited_until = self.limited_until.max(until);
    }

    fn schedule(&mut self, at: i64, until: i64) {
        self.remember_limit(until);
        let earliest = at.max(self.last).max(self.limited_until.saturating_sub(1));
        let step = self.form.period();
        self.next = self
            .anchor
            .saturating_add(((earliest - self.anchor).div_euclid(step) + 1).saturating_mul(step));
        self.phase = Phase::Waiting;
        self.message = if self.pending.is_some() && self.next < self.start {
            format!("下次核实 {}", time(self.next))
        } else if self.target() >= self.start {
            "等待截止，会议开始前已无轮询时刻".into()
        } else {
            format!("计划提交 {}", self.target_text())
        };
    }
    pub fn summary(&self) -> String {
        if self.phase == Phase::Idle {
            return "尚未启动".into();
        }
        let detail = if matches!(
            self.phase,
            Phase::Review | Phase::Success | Phase::Confirmed | Phase::Rejected
        ) {
            format!(
                " · {} · {} {}–{} · {} · {}",
                self.room,
                self.form.date,
                self.form.from,
                self.form.to,
                self.form.topic,
                self.owner
            )
        } else {
            String::new()
        };
        format!("{} · 已尝试 {} 轮{detail}", self.message, self.rounds)
    }
}

pub fn test_login(user: &str, password: &str, cancel: &dyn Fn() -> bool) -> Result<()> {
    let _scope = jchtools_foundation::logging::operation_span("meeting", "test_login").entered();
    tracing::info!(
        event = "meeting_test_login_started",
        account = user,
        "测试会议登录"
    );
    let (name, secret) = store::resolve(user, password).inspect_err(|_| {
        tracing::error!(
            event = "meeting_test_login_failed",
            stage = "resolve_account",
            sent = false,
            "无法取得本次登录凭据"
        );
    })?;
    let mut client = api::open(name, secret).inspect_err(|_| {
        tracing::error!(
            event = "meeting_test_login_failed",
            stage = "open_transport",
            sent = false,
            "无法创建会议服务连接"
        );
    })?;
    client.login(cancel).map_err(|e| e.text().into())
}
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RoomSearch {
    pub rooms: Vec<Room>,
    pub truncated: bool,
}

pub fn query(
    keyword: &str,
    capacity: u32,
    epoch: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<RoomSearch> {
    if keyword.trim().is_empty() {
        return Err("请填写会议地点".into());
    }
    if capacity == 0 {
        return Err("最少人数须为正整数".into());
    }
    let (name, secret) = store::credentials(epoch)?;
    let mut client = api::open(name, secret)?;
    let invalid = || cancel() || !account().is_ok_and(|(_, version)| version == epoch);
    client
        .search_with_scope(keyword.trim(), capacity, &invalid)
        .map_err(|e| e.text().into())
}
