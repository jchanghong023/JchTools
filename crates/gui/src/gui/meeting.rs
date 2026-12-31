//! 会议预约界面。网络、凭据和状态读写都由工作线程执行。
use chrono::{Datelike, NaiveDate};
use jchtools_meeting_booking::{self as mb, Form, Phase, Task};
use jchtools_ui::{AppWindow, Meeting, MeetingFormErrors, MeetingRoom, PageKey};
use slint::{ComponentHandle, Model, Timer, TimerMode, VecModel};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Default)]
struct Revisions {
    search: AtomicU64,
    login: AtomicU64,
    status: AtomicU64,
    reading: AtomicBool,
    workers: AtomicUsize,
}

#[derive(PartialEq, Eq)]
enum PollResult {
    Apply,
    Retry,
    Ignore,
}

impl Revisions {
    fn begin_poll(&self, pending: bool, saving: bool) -> Option<u64> {
        if pending || saving || self.reading.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(self.status.load(Ordering::Relaxed))
    }

    fn finish_poll(&self, version: u64, screen: PageKey) -> PollResult {
        self.reading.store(false, Ordering::Relaxed);
        if self.status.load(Ordering::Relaxed) == version {
            PollResult::Apply
        } else if matches!(screen, PageKey::Settings | PageKey::Meeting) {
            PollResult::Retry
        } else {
            PollResult::Ignore
        }
    }

    fn invalidate_interactive_requests(&self) {
        self.search.fetch_add(1, Ordering::Relaxed);
        self.login.fetch_add(1, Ordering::Relaxed);
    }

    fn invalidate_status(&self) {
        self.status.fetch_add(1, Ordering::Relaxed);
    }

    fn search_is_current(&self, version: u64) -> bool {
        self.search.load(Ordering::Relaxed) == version
    }

    fn accepts_search(&self, version: u64, screen: PageKey) -> bool {
        screen == PageKey::Meeting && self.search_is_current(version)
    }

    fn login_is_current(&self, serial: u64) -> bool {
        self.login.load(Ordering::Relaxed) == serial
    }

    fn login_feedback(&self, serial: u64, result: mb::Result<()>) -> Option<String> {
        self.login_is_current(serial)
            .then(|| result.map_or_else(std::convert::identity, |()| "验证成功".into()))
    }

    #[cfg(any(windows, test))]
    fn has_worker(&self) -> bool {
        self.workers.load(Ordering::Acquire) != 0
    }
}

struct Foreground(Arc<Revisions>);

impl Foreground {
    fn new(rev: &Arc<Revisions>) -> Self {
        rev.workers.fetch_add(1, Ordering::Relaxed);
        Self(rev.clone())
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.0.workers.fetch_sub(1, Ordering::Release);
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        self.rev.invalidate_interactive_requests();
    }
}
#[derive(Default)]
pub(super) struct Observer {
    rev: Arc<Revisions>,
    poll: Timer,
    debounce: Timer,
}

fn date(v: &Meeting<'_>, d: NaiveDate) {
    v.set_year(d.year());
    v.set_month(i32::try_from(d.month()).unwrap_or_default());
    v.set_day(i32::try_from(d.day()).unwrap_or_default());
    v.set_date(d.to_string().into());
}
fn selection_summary(items: &[MeetingRoom]) -> (bool, i32) {
    let count = items.iter().filter(|r| r.chosen).count();
    (
        !items.is_empty() && count == items.len(),
        i32::try_from(count).unwrap_or_default(),
    )
}

fn rows(v: &Meeting<'_>, items: Vec<MeetingRoom>) {
    let (all, count) = selection_summary(&items);
    v.set_all_chosen(all);
    v.set_selected(count);
    v.set_rooms(Rc::new(VecModel::from(items)).into());
}

fn clear_rooms(v: &Meeting<'_>) {
    v.set_search_failed(false);
    v.set_scope_limited(false);
    rows(v, Vec::new());
}
fn choices(items: impl IntoIterator<Item = MeetingRoom>) -> BTreeSet<String> {
    items
        .into_iter()
        .filter(|r| r.chosen)
        .map(|r| r.key.to_string())
        .collect()
}

struct FormInput<'a> {
    location: &'a str,
    people: &'a str,
    date: &'a str,
    start_time: &'a str,
    end_time: &'a str,
    topic: &'a str,
    interval: &'a str,
    unit: i32,
    immediate: bool,
}

const LOCATION_REQUIRED: &str = "请填写会议地点";
const PEOPLE_POSITIVE: &str = "最少人数须为正整数";
const INTERVAL_POSITIVE: &str = "轮询间隔须为正整数";

fn positive_number(input: &str) -> Option<u32> {
    input.trim().parse().ok().filter(|&number| number > 0)
}

fn set_schedule_errors(errors: &mut MeetingFormErrors, schedule: mb::ScheduleErrors) {
    errors.date = schedule.date.into();
    errors.start_time = schedule.start_time.into();
    errors.end_time = schedule.end_time.into();
}

fn refresh_appointment_errors(v: &Meeting<'_>, at: i64) {
    let mut errors = v.get_form_errors();
    if !errors.date.is_empty() || !errors.start_time.is_empty() || !errors.end_time.is_empty() {
        let schedule = mb::schedule_errors(
            v.get_date().as_str(),
            v.get_start_time().as_str(),
            v.get_end_time().as_str(),
            at,
        );
        if !errors.date.is_empty() {
            errors.date = schedule.date.into();
        }
        if !errors.start_time.is_empty() {
            errors.start_time = schedule.start_time.into();
        }
        if !errors.end_time.is_empty() {
            errors.end_time = schedule.end_time.into();
        }
    }
    if !errors.interval.is_empty() && positive_number(v.get_interval().as_str()).is_some() {
        errors.interval = "".into();
    }
    v.set_form_errors(errors);
}

impl FormInput<'_> {
    fn parse(
        self,
        at: i64,
        selection: impl FnOnce() -> Option<BTreeSet<String>>,
    ) -> Result<Form, MeetingFormErrors> {
        let location = self.location.trim();
        let capacity = positive_number(self.people);
        let interval = positive_number(self.interval);
        let schedule = mb::schedule_errors(self.date, self.start_time, self.end_time, at);
        match (capacity, interval) {
            (Some(capacity), Some(interval))
                if !location.is_empty()
                    && schedule.date.is_empty()
                    && schedule.start_time.is_empty()
                    && schedule.end_time.is_empty() =>
            {
                return Ok(Form {
                    keyword: location.to_owned(),
                    capacity,
                    date: self.date.to_owned(),
                    from: self.start_time.to_owned(),
                    to: self.end_time.to_owned(),
                    topic: self.topic.to_owned(),
                    interval,
                    minutes: self.unit == 1,
                    immediate: self.immediate,
                    selection: selection(),
                    selection_names: Default::default(),
                });
            }
            _ => {}
        }
        let mut errors = MeetingFormErrors {
            location: match location.is_empty() {
                true => LOCATION_REQUIRED,
                false => "",
            }
            .into(),
            people: if capacity.is_none() { PEOPLE_POSITIVE } else { "" }.into(),
            interval: if interval.is_none() { INTERVAL_POSITIVE } else { "" }.into(),
            ..Default::default()
        };
        set_schedule_errors(&mut errors, schedule);
        Err(errors)
    }
}

fn form(v: &Meeting<'_>, at: i64) -> Result<Form, MeetingFormErrors> {
    let mut selected = None;
    let mut form = FormInput {
        location: v.get_location().as_str(),
        people: v.get_people().as_str(),
        date: v.get_date().as_str(),
        start_time: v.get_start_time().as_str(),
        end_time: v.get_end_time().as_str(),
        topic: v.get_topic().as_str(),
        interval: v.get_interval().as_str(),
        unit: v.get_unit(),
        immediate: v.get_immediate(),
    }
    .parse(at, || {
        if !v.get_specific() {
            return None;
        }
        let names = selected.insert(
            v.get_rooms()
                .iter()
                .filter(|room| room.chosen)
                .map(|room| (room.key.to_string(), room.name.to_string()))
                .collect::<BTreeMap<_, _>>(),
        );
        Some(names.keys().cloned().collect())
    })?;
    if let Some(names) = selected {
        form.selection_names = names;
    }
    Ok(form)
}

fn locked_rooms(form: &Form) -> String {
    let mut labels = String::new();
    for (index, id) in form.selection.iter().flatten().enumerate() {
        if index != 0 {
            labels.push('\n');
        }
        if let Some(name) = form.selection_names.get(id) {
            labels.push_str(name);
        } else {
            let _ = write!(labels, "会议室 ID：{id}（旧任务未保存名称）");
        }
    }
    labels
}

fn reset(v: &Meeting<'_>, tomorrow: impl FnOnce() -> NaiveDate) {
    v.set_fresh(true);
    v.set_success(false);
    v.set_immediate(false);
    v.set_specific(false);
    v.set_topic("".into());
    date(v, tomorrow());
    clear_rooms(v);
    v.set_locked_rooms("".into());
    v.set_status("尚未启动".into());
    v.set_error("".into());
    v.set_form_errors(MeetingFormErrors::default());
}

struct ShownTask<'a> {
    loaded: bool,
    id: &'a str,
    fresh: bool,
    active: bool,
    specific: bool,
    logs: &'a str,
}

struct TaskUpdate<'a> {
    changed: bool,
    restore: Option<(&'a Form, Option<NaiveDate>)>,
    active: bool,
    stopping: bool,
    outcome: Option<(bool, String)>,
    reselect: bool,
    logs: Option<String>,
}

fn task_update<'a>(shown: ShownTask<'_>, task: &'a Task) -> TaskUpdate<'a> {
    let changed = !shown.loaded || shown.id != task.id;
    let reset = changed && task.id.is_empty();
    let fresh = reset || (!changed && shown.fresh);
    let specific = if changed {
        !reset && task.form.selection.is_some()
    } else {
        shown.specific
    };
    let active = task.phase.active();
    let ended = shown.active && !active;
    let success = !fresh && matches!(task.phase, Phase::Success | Phase::Confirmed);
    let logs = task
        .logs
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    TaskUpdate {
        changed,
        restore: (changed && !reset).then(|| {
            (
                &task.form,
                NaiveDate::parse_from_str(&task.form.date, "%Y-%m-%d").ok(),
            )
        }),
        active,
        stopping: task.phase == Phase::Stopping,
        outcome: (!fresh).then(|| (success, task.summary())),
        reselect: (changed || ended) && !active && specific && !success,
        logs: (shown.logs != logs).then_some(logs),
    }
}

fn present(v: &Meeting<'_>, t: &Task, rev: &Revisions, tomorrow: impl FnOnce() -> NaiveDate) {
    let update = task_update(
        ShownTask {
            loaded: v.get_loaded(),
            id: v.get_task_id().as_str(),
            active: v.get_active(),
            fresh: v.get_fresh(),
            specific: v.get_specific(),
            logs: v.get_logs().as_str(),
        },
        t,
    );
    if update.changed {
        rev.search.fetch_add(1, Ordering::Relaxed);
        v.set_querying(false);
        v.set_task_id(t.id.as_str().into());
        v.set_fresh(false);
        if let Some((f, date_value)) = update.restore {
            v.set_form_errors(MeetingFormErrors::default());
            v.set_location(f.keyword.as_str().into());
            v.set_people(f.capacity.to_string().into());
            if let Some(d) = date_value {
                date(v, d);
            }
            v.set_start_time(f.from.as_str().into());
            v.set_end_time(f.to.as_str().into());
            v.set_topic(f.topic.as_str().into());
            v.set_interval(f.interval.to_string().into());
            v.set_immediate(f.immediate);
            v.set_unit(i32::from(f.minutes));
            v.set_specific(f.selection.is_some());
            v.set_locked_rooms(locked_rooms(f).into());
            clear_rooms(v);
        } else {
            reset(v, tomorrow);
        }
    }
    v.set_active(update.active);
    v.set_stopping(update.stopping);
    if let Some((success, status)) = update.outcome {
        v.set_success(success);
        v.set_status(status.into());
    }
    if update.reselect {
        v.set_error("重新启动前，请查询并重新勾选指定会议室".into());
    }
    if let Some(logs) = update.logs {
        v.set_logs(logs.into());
    }
}

type Account = (String, String);
type Snapshot = (String, String, Task);

fn read_snapshot(
    account: impl FnOnce() -> mb::Result<Account>,
    snapshot: impl FnOnce() -> mb::Result<Task>,
) -> mb::Result<Snapshot> {
    let (account, epoch) = account()?;
    Ok((account, epoch, snapshot()?))
}

fn apply_account(v: &Meeting<'_>, rev: &Revisions, (account, epoch): Account) {
    if !v.get_account_loaded() || v.get_epoch().as_str() != epoch {
        rev.invalidate_interactive_requests();
        v.set_testing(false);
        v.set_querying(false);
        clear_rooms(v);
        v.set_epoch(epoch.into());
        v.set_saved(account.as_str().into());
        v.set_account(account.into());
        v.set_password("".into());
        v.set_password_edited(false);
        v.set_feedback("".into());
    }
    v.set_account_loaded(true);
}

fn apply(
    v: &Meeting<'_>,
    rev: &Revisions,
    result: mb::Result<Snapshot>,
    tomorrow: impl FnOnce() -> NaiveDate,
) {
    match result {
        Ok((account, epoch, task)) => {
            v.set_poll_error("".into());
            apply_account(v, rev, (account, epoch));
            present(v, &task, rev, tomorrow);
            v.set_loaded(true);
        }
        Err(e) => v.set_poll_error(e.into()),
    }
}
fn search_result(
    selected: &BTreeSet<String>,
    result: mb::Result<mb::RoomSearch>,
) -> mb::Result<(Vec<MeetingRoom>, &'static str, bool)> {
    let mb::RoomSearch { rooms, truncated } = result?;
    let notice = match (rooms.is_empty(), truncated) {
        (true, true) => "已查询的会议室中没有匹配项",
        (true, false) => "没有匹配的会议室",
        (false, _) => "",
    };
    let rooms = rooms
        .into_iter()
        .map(|r| {
            let id = r.key();
            MeetingRoom {
                chosen: selected.contains(&id),
                key: id.into(),
                name: r.name.into(),
                capacity: format!("{} 人", r.capacity).into(),
                advance: r
                    .advance
                    .map_or_else(|| "—".into(), |n| format!("{n} 天").into()),
                duration: r
                    .limit
                    .map_or_else(|| "—".into(), |n| format!("{n} 分钟").into()),
            }
        })
        .collect();
    Ok((rooms, notice, truncated))
}

struct SearchInput {
    key: String,
    capacity: u32,
    selected: BTreeSet<String>,
    epoch: String,
}

impl SearchInput {
    fn new(v: &Meeting<'_>) -> Self {
        Self {
            key: v.get_location().trim().to_owned(),
            capacity: v.get_people().trim().parse().unwrap_or_default(),
            selected: choices(v.get_rooms().iter()),
            epoch: v.get_epoch().to_string(),
        }
    }
}

fn finish_search(
    v: &Meeting<'_>,
    rev: &Revisions,
    version: u64,
    screen: PageKey,
    selected: &BTreeSet<String>,
    result: mb::Result<mb::RoomSearch>,
) {
    if !rev.accepts_search(version, screen) {
        return;
    }
    v.set_querying(false);
    match search_result(selected, result) {
        Ok((items, notice, truncated)) => {
            v.set_search_failed(false);
            v.set_scope_limited(truncated);
            v.set_error(notice.into());
            rows(v, items);
        }
        Err(error) => {
            // 暂不显示旧列表，但保留它的勾选供同条件重试；成功后只带回仍匹配的 ID。
            v.set_search_failed(true);
            v.set_scope_limited(false);
            v.set_selected(0);
            v.set_all_chosen(false);
            v.set_error(error.into());
        }
    }
}

fn configure_account<'a>(
    entered: Option<(&'a str, &'a str)>,
    configure: impl FnOnce(Option<(&'a str, &'a str)>) -> mb::Result<()>,
    account: impl FnOnce() -> mb::Result<Account>,
) -> (mb::Result<Account>, Option<&'static str>) {
    let result = configure(entered).and_then(|()| account());
    let notice = result.is_ok().then_some(if entered.is_some() {
        "已保存"
    } else {
        "已清除"
    });
    (result, notice)
}

enum CredentialWork {
    Test(u64),
    Configure { clear: bool },
}

fn prepare_credentials(v: &Meeting<'_>, rev: &Revisions, action: &str) -> Option<CredentialWork> {
    let serial = rev.login.fetch_add(1, Ordering::Relaxed) + 1;
    v.set_feedback("".into());
    v.set_testing(false);
    if action == "password" {
        v.set_password_edited(true);
    }
    if matches!(action, "credentials" | "password") {
        return None;
    }
    let test = action == "test";
    if test && v.get_password_edited() && v.get_password().is_empty() {
        v.set_feedback("请输入密码".into());
        return None;
    }
    if !test {
        rev.search.fetch_add(1, Ordering::Relaxed);
        v.set_querying(false);
    }
    v.set_testing(test);
    v.set_saving(!test);
    rev.invalidate_status();
    Some(if test {
        CredentialWork::Test(serial)
    } else {
        CredentialWork::Configure {
            clear: action == "clear",
        }
    })
}

fn finish_login(v: &Meeting<'_>, rev: &Revisions, serial: u64, result: mb::Result<()>) {
    if let Some(feedback) = rev.login_feedback(serial, result) {
        v.set_testing(false);
        v.set_feedback(feedback.into());
    }
}

fn finish_credentials(
    v: &Meeting<'_>,
    rev: &Revisions,
    result: mb::Result<Account>,
    notice: Option<&str>,
) {
    v.set_saving(false);
    match result {
        Ok(account) => {
            apply_account(v, rev, account);
            if let Some(notice) = notice {
                v.set_feedback(notice.into());
            }
        }
        Err(error) => v.set_feedback(error.into()),
    }
}

enum BookingAction {
    Start,
    Stop,
    Erase,
}

enum BookingRequest {
    Start(Form),
    Stop,
    Erase,
}

fn prepare_booking(
    action: BookingAction,
    pending: bool,
    saving: bool,
    form: impl FnOnce() -> Result<Form, MeetingFormErrors>,
) -> Result<Option<BookingRequest>, MeetingFormErrors> {
    if pending || saving {
        return Ok(None);
    }
    Ok(Some(match action {
        BookingAction::Start => BookingRequest::Start(form()?),
        BookingAction::Stop => BookingRequest::Stop,
        BookingAction::Erase => BookingRequest::Erase,
    }))
}

fn begin_booking(
    v: &Meeting<'_>,
    rev: &Revisions,
    action: BookingAction,
    now: impl FnOnce() -> i64,
) -> Option<BookingRequest> {
    if matches!(action, BookingAction::Start)
        && v.get_specific()
        && (v.get_querying() || v.get_search_failed())
    {
        return None;
    }
    let request = match prepare_booking(action, v.get_pending(), v.get_saving(), || form(v, now())) {
        Ok(Some(request)) => request,
        Ok(None) => return None,
        Err(errors) => {
            v.set_error("".into());
            v.set_form_errors(errors);
            return None;
        }
    };
    if matches!(request, BookingRequest::Start(_)) {
        v.set_form_errors(MeetingFormErrors::default());
    }
    v.set_error("".into());
    v.set_pending(true);
    rev.invalidate_status();
    Some(request)
}

fn finish_booking(
    v: &Meeting<'_>,
    rev: &Revisions,
    snapshot: mb::Result<Snapshot>,
    outcome: Result<(), mb::StartError>,
    tomorrow: impl FnOnce() -> NaiveDate,
) {
    v.set_pending(false);
    apply(v, rev, snapshot, tomorrow);
    match outcome {
        Ok(()) => {}
        Err(mb::StartError::Operation(error)) => v.set_error(error.into()),
        Err(mb::StartError::Schedule(schedule)) => {
            let mut errors = v.get_form_errors();
            set_schedule_errors(&mut errors, schedule);
            v.set_form_errors(errors);
        }
    }
}

fn execute_booking(
    request: BookingRequest,
    target: &str,
    start: impl FnOnce(Form, &str) -> Result<(), mb::StartError>,
    stop: impl FnOnce(&str) -> mb::Result<()>,
    erase: impl FnOnce(&str) -> mb::Result<()>,
    refresh: impl FnOnce() -> mb::Result<Snapshot>,
) -> (Result<(), mb::StartError>, mb::Result<Snapshot>) {
    let outcome = match request {
        BookingRequest::Start(form) => start(form, target),
        BookingRequest::Stop => stop(target).map_err(mb::StartError::Operation),
        BookingRequest::Erase => erase(target).map_err(mb::StartError::Operation),
    };
    (outcome, refresh())
}

fn change_page(v: &Meeting<'_>, rev: &Revisions, screen: PageKey) {
    rev.invalidate_interactive_requests();
    rev.invalidate_status();
    v.set_testing(false);
    v.set_querying(false);
    if screen != PageKey::Settings {
        v.set_password("".into());
        v.set_password_edited(false);
        v.set_feedback("".into());
        v.set_account(v.get_saved());
    }
}

fn update_search_errors(v: &Meeting<'_>, report_invalid: bool) -> bool {
    let has_location = !v.get_location().trim().is_empty();
    let has_capacity = positive_number(v.get_people().as_str()).is_some();
    let mut errors = v.get_form_errors();
    if report_invalid || !errors.location.is_empty() {
        errors.location = if has_location { "" } else { LOCATION_REQUIRED }.into();
    }
    if report_invalid || !errors.people.is_empty() {
        errors.people = if has_capacity { "" } else { PEOPLE_POSITIVE }.into();
    }
    v.set_form_errors(errors);
    has_location && has_capacity
}

fn prepare_search(
    v: &Meeting<'_>,
    rev: &Revisions,
    filter_changed: bool,
    report_invalid: bool,
) -> Option<u64> {
    if v.get_saving() || v.get_active() || v.get_pending() {
        return None;
    }
    let version = rev.search.fetch_add(1, Ordering::Relaxed) + 1;
    if filter_changed {
        clear_rooms(v);
    }
    v.set_error("".into());
    let valid = update_search_errors(v, report_invalid);
    let query = valid && v.get_specific() && !v.get_saved().is_empty();
    v.set_querying(query);
    query.then_some(version)
}

fn new_draft(v: &Meeting<'_>, rev: &Revisions, tomorrow: impl FnOnce() -> NaiveDate) {
    rev.search.fetch_add(1, Ordering::Relaxed);
    v.set_querying(false);
    reset(v, tomorrow);
}

enum Job {
    Poll(u64),
    Search(u64, SearchInput),
    TestLogin(u64, String, String),
    Configure(Option<(String, String)>),
    Booking(BookingRequest, String),
}

enum Completion {
    Poll(u64, mb::Result<Snapshot>),
    Search {
        version: u64,
        input: SearchInput,
        result: Option<mb::Result<mb::RoomSearch>>,
    },
    TestLogin(u64, mb::Result<()>),
    Configure(mb::Result<Account>, Option<&'static str>),
    Booking(Result<(), mb::StartError>, mb::Result<Snapshot>),
}

trait BookingBackend {
    fn account(&self) -> mb::Result<Account>;
    fn read(&self) -> mb::Result<Snapshot>;
    fn query(
        &self,
        key: &str,
        capacity: u32,
        epoch: &str,
        cancel: &dyn Fn() -> bool,
    ) -> mb::Result<mb::RoomSearch>;
    fn test_login(&self, user: &str, password: &str, cancel: &dyn Fn() -> bool) -> mb::Result<()>;
    fn configure(&self, pair: Option<(&str, &str)>) -> mb::Result<()>;
    fn start(&self, form: Form, epoch: &str) -> Result<(), mb::StartError>;
    fn stop(&self, id: &str) -> mb::Result<()>;
    fn clear_logs(&self, id: &str) -> mb::Result<()>;
}

impl Job {
    fn poll(v: &Meeting<'_>, rev: &Revisions) -> Option<Self> {
        rev.begin_poll(v.get_pending(), v.get_saving())
            .map(Self::Poll)
    }

    fn poll_page(v: &Meeting<'_>, rev: &Revisions, screen: PageKey) -> Option<Self> {
        match screen {
            PageKey::Meeting | PageKey::Settings => Self::poll(v, rev),
            _ => None,
        }
    }

    fn search(v: &Meeting<'_>, rev: &Revisions, version: u64) -> Option<Self> {
        (rev.search_is_current(version) && !v.get_saving())
            .then(|| Self::Search(version, SearchInput::new(v)))
    }

    fn credentials(v: &Meeting<'_>, rev: &Revisions, action: &str) -> Option<Self> {
        let entered = || (v.get_account().to_string(), v.get_password().to_string());
        Some(match prepare_credentials(v, rev, action)? {
            CredentialWork::Test(serial) => {
                let (user, password) = entered();
                Self::TestLogin(serial, user, password)
            }
            CredentialWork::Configure { clear } => Self::Configure((!clear).then(entered)),
        })
    }

    fn booking(v: &Meeting<'_>, rev: &Revisions, action: BookingAction) -> Option<Self> {
        let request = begin_booking(v, rev, action, mb::now)?;
        let target = match request {
            BookingRequest::Start(_) => v.get_epoch(),
            BookingRequest::Stop | BookingRequest::Erase => v.get_task_id(),
        };
        Some(Self::Booking(request, target.to_string()))
    }

    fn foreground(&self, rev: &Arc<Revisions>) -> Option<Foreground> {
        matches!(
            self,
            Self::Search(..) | Self::TestLogin(..) | Self::Configure(..)
        )
        .then(|| Foreground::new(rev))
    }

    fn run(self, rev: &Revisions, backend: &impl BookingBackend) -> Completion {
        match self {
            Self::Poll(version) => Completion::Poll(version, backend.read()),
            Self::Search(version, input) => {
                let result = backend.query(&input.key, input.capacity, &input.epoch, &|| {
                    !rev.search_is_current(version)
                });
                // 最后一页发出后另一窗口也能重存凭据；收到结果后再读一次真实代次。
                let result = if rev.search_is_current(version) {
                    match backend.account() {
                        Ok((_, epoch)) if epoch == input.epoch => Some(result),
                        Ok(_) => None,
                        Err(error) => Some(Err(error)),
                    }
                } else {
                    None
                };
                Completion::Search {
                    version,
                    input,
                    result,
                }
            }
            Self::TestLogin(serial, user, password) => {
                let result =
                    backend.test_login(&user, &password, &|| !rev.login_is_current(serial));
                Completion::TestLogin(serial, result)
            }
            Self::Configure(entered) => {
                let (account, notice) = configure_account(
                    entered
                        .as_ref()
                        .map(|(user, password)| (user.as_str(), password.as_str())),
                    |pair| backend.configure(pair),
                    || backend.account(),
                );
                Completion::Configure(account, notice)
            }
            Self::Booking(request, target) => {
                let (outcome, snapshot) = execute_booking(
                    request,
                    &target,
                    |form, epoch| backend.start(form, epoch),
                    |id| backend.stop(id),
                    |id| backend.clear_logs(id),
                    || backend.read(),
                );
                Completion::Booking(outcome, snapshot)
            }
        }
    }
}

impl Completion {
    fn apply(
        self,
        v: &Meeting<'_>,
        rev: &Revisions,
        screen: PageKey,
        tomorrow: impl FnOnce() -> NaiveDate,
    ) -> Option<Job> {
        match self {
            Self::Poll(version, snapshot) => match rev.finish_poll(version, screen) {
                PollResult::Apply => apply(v, rev, snapshot, tomorrow),
                PollResult::Retry => return Job::poll_page(v, rev, screen),
                PollResult::Ignore => {}
            },
            Self::Search {
                version,
                input,
                result,
            } => {
                if !v.get_saving() && v.get_epoch().as_str() == input.epoch {
                    if let Some(result) = result {
                        finish_search(v, rev, version, screen, &input.selected, result);
                    }
                }
            }
            Self::TestLogin(serial, result) => finish_login(v, rev, serial, result),
            Self::Configure(account, notice) => finish_credentials(v, rev, account, notice),
            Self::Booking(outcome, snapshot) => finish_booking(v, rev, snapshot, outcome, tomorrow),
        }
        None
    }
}

enum Effect {
    Page { first: Option<Job>, repeat: bool },
    Search(Option<u64>),
    Run(Job),
}

fn route_action(
    v: &Meeting<'_>,
    rev: &Revisions,
    action: &str,
    screen: PageKey,
    blocked: impl FnOnce() -> bool,
    tomorrow: impl FnOnce() -> NaiveDate,
) -> Option<Effect> {
    if action == "page" {
        change_page(v, rev, screen);
        return Some(Effect::Page {
            first: Job::poll_page(v, rev, screen),
            repeat: matches!(screen, PageKey::Meeting | PageKey::Settings),
        });
    }
    if blocked() {
        return None;
    }
    if screen == PageKey::Settings {
        return Job::credentials(v, rev, action).map(Effect::Run);
    }
    if screen != PageKey::Meeting {
        return None;
    }
    let booking = match action {
        "filter" | "specific" | "query" => {
            return Some(Effect::Search(prepare_search(
                v,
                rev,
                action != "query",
                action == "query" || (action == "filter" && v.get_specific()),
            )));
        }
        "schedule" => {
            refresh_appointment_errors(v, mb::now());
            return None;
        }
        "new" => {
            new_draft(v, rev, tomorrow);
            return Some(Effect::Search(None));
        }
        "start" => BookingAction::Start,
        "erase" => BookingAction::Erase,
        "stop" => BookingAction::Stop,
        _ => return None,
    };
    Job::booking(v, rev, booking).map(Effect::Run)
}

struct SystemBackend;

impl BookingBackend for SystemBackend {
    fn account(&self) -> mb::Result<Account> {
        mb::account()
    }

    fn read(&self) -> mb::Result<Snapshot> {
        read_snapshot(|| self.account(), mb::snapshot)
    }

    fn query(
        &self,
        key: &str,
        capacity: u32,
        epoch: &str,
        cancel: &dyn Fn() -> bool,
    ) -> mb::Result<mb::RoomSearch> {
        mb::query(key, capacity, epoch, cancel)
    }

    fn test_login(&self, user: &str, password: &str, cancel: &dyn Fn() -> bool) -> mb::Result<()> {
        mb::test_login(user, password, cancel)
    }

    fn configure(&self, pair: Option<(&str, &str)>) -> mb::Result<()> {
        mb::configure(pair)
    }

    fn start(&self, form: Form, epoch: &str) -> Result<(), mb::StartError> {
        mb::start(form, epoch)
    }

    fn stop(&self, id: &str) -> mb::Result<()> {
        mb::stop(id)
    }

    fn clear_logs(&self, id: &str) -> mb::Result<()> {
        mb::clear_logs(id)
    }
}

fn spawn(ui: &AppWindow, rev: &Arc<Revisions>, job: Job) {
    let weak = ui.as_weak();
    let worker = job.foreground(rev);
    let rev = Arc::clone(rev);
    std::thread::spawn(move || {
        let _worker = worker;
        let completion = job.run(&rev, &SystemBackend);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if let Some(job) = completion.apply(
                &ui.global::<Meeting<'_>>(),
                &rev,
                ui.get_active_page(),
                mb::tomorrow,
            ) {
                spawn(&ui, &rev, job);
            }
        });
    });
}

fn schedule(
    timer: &Timer,
    ui: &AppWindow,
    rev: &Arc<Revisions>,
    mode: TimerMode,
    delay: Duration,
    next: impl Fn(&Meeting<'_>, &Revisions) -> Option<Job> + 'static,
) {
    let weak = ui.as_weak();
    let rev = Arc::clone(rev);
    timer.start(mode, delay, move || {
        if let Some(ui) = weak.upgrade() {
            if let Some(job) = next(&ui.global::<Meeting<'_>>(), &rev) {
                spawn(&ui, &rev, job);
            }
        }
    });
}

impl Observer {
    #[cfg(windows)]
    pub(super) fn active(&self) -> bool {
        self.debounce.running() || self.rev.has_worker()
    }

    #[cfg(windows)]
    pub(super) fn stop_for_exit(&self) {
        self.poll.stop();
        self.debounce.stop();
        self.rev.invalidate_interactive_requests();
    }

    fn observe(&self, ui: &AppWindow) {
        schedule(
            &self.poll,
            ui,
            &self.rev,
            TimerMode::Repeated,
            Duration::from_secs(1),
            |v, rev| Job::poll(v, rev),
        );
    }

    #[cfg(windows)]
    pub(super) fn resume_after_close(&self, ui: &AppWindow) {
        let view = ui.global::<Meeting<'_>>();
        view.set_testing(false);
        view.set_querying(false);
        self.rev.invalidate_status();
        if matches!(ui.get_active_page(), PageKey::Meeting | PageKey::Settings) {
            self.observe(ui);
        }
    }

    fn action(
        &self,
        ui: &AppWindow,
        action: &str,
        exit_paused: impl FnOnce() -> bool,
        submit: impl FnOnce(Job),
    ) {
        let v = ui.global::<Meeting<'_>>();
        let rev = &self.rev;
        let effect = route_action(
            &v,
            rev,
            action,
            ui.get_active_page(),
            || exit_paused() || ui.get_confirm_kind() != 0,
            mb::tomorrow,
        );
        match effect {
            Some(Effect::Page { first, repeat }) => {
                self.poll.stop();
                self.debounce.stop();
                if let Some(job) = first {
                    submit(job);
                }
                if repeat {
                    self.observe(ui);
                }
            }
            Some(Effect::Search(version)) => {
                self.debounce.stop();
                if let Some(version) = version {
                    schedule(
                        &self.debounce,
                        ui,
                        rev,
                        TimerMode::SingleShot,
                        Duration::from_millis(300),
                        move |v, rev| Job::search(v, rev, version),
                    );
                }
            }
            Some(Effect::Run(job)) => submit(job),
            None => {}
        }
    }
}

fn pick_date(v: &Meeting<'_>, year: i32, month: i32, day: i32) {
    let (Ok(month), Ok(day)) = (u32::try_from(month), u32::try_from(day)) else {
        return;
    };
    if let Some(value) = NaiveDate::from_ymd_opt(year, month, day) {
        date(v, value);
    }
}

fn time_part(s: &str, i: i32) -> i32 {
    s.trim()
        .split(':')
        .nth(usize::from(i != 0))
        .and_then(|n| n.parse::<i32>().ok())
        .unwrap_or_default()
        .clamp(0, if i == 0 { 23 } else { 59 })
}

fn choose(items: &mut [MeetingRoom], index: i32, on: bool) {
    for (i, r) in items.iter_mut().enumerate() {
        if index < 0 || usize::try_from(index) == Ok(i) {
            r.chosen = on;
        }
    }
}

fn change_selection(v: &Meeting<'_>, index: i32, on: bool) {
    if v.get_search_failed() || v.get_querying() || v.get_active() {
        return;
    }
    let mut items: Vec<_> = v.get_rooms().iter().collect();
    choose(&mut items, index, on);
    rows(v, items);
}

pub(super) fn wire(ui: &AppWindow) -> Rc<Observer> {
    let v = ui.global::<Meeting<'_>>();
    let observer = Rc::new(Observer::default());
    let weak = ui.as_weak();
    let active = Rc::downgrade(&observer);
    v.on_action(move |a| {
        if let (Some(ui), Some(observer)) = (weak.upgrade(), active.upgrade()) {
            observer.action(&ui, a.as_str(), super::exit_paused, |job| {
                spawn(&ui, &observer.rev, job);
            });
        }
    });
    let weak = ui.as_weak();
    v.on_set_date(move |year, month, day| {
        if let Some(ui) = weak.upgrade() {
            let v = ui.global::<Meeting<'_>>();
            pick_date(&v, year, month, day);
            refresh_appointment_errors(&v, mb::now());
        }
    });
    v.on_part(|s, i| time_part(s.as_str(), i));
    let weak = ui.as_weak();
    v.on_choose(move |index, on| {
        if let Some(ui) = weak.upgrade() {
            change_selection(&ui.global::<Meeting<'_>>(), index, on);
        }
    });
    observer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::model_fixture::model;

    fn tomorrow() -> NaiveDate {
        NaiveDate::from_ymd_opt(2028, 6, 12).unwrap()
    }

    fn room(id: &str) -> mb::Room {
        mb::Room {
            id: serde_json::json!(id),
            name: format!("会议室 {id}"),
            capacity: 12,
            advance: None,
            limit: None,
        }
    }

    fn room_list(rooms: Vec<mb::Room>) -> mb::RoomSearch {
        mb::RoomSearch {
            rooms,
            truncated: false,
        }
    }

    #[derive(Clone, Copy)]
    enum QueryEffect {
        Interrupted,
        CredentialChanged,
        Truncated,
    }

    struct Offline(
        std::cell::RefCell<Snapshot>,
        std::cell::Cell<Option<QueryEffect>>,
    );

    impl Offline {
        fn with_account(name: &str) -> Self {
            Self(
                std::cell::RefCell::new((name.into(), "epoch".into(), Task::default())),
                std::cell::Cell::new(None),
            )
        }
    }

    impl BookingBackend for Offline {
        fn account(&self) -> mb::Result<Account> {
            let state = self.0.borrow();
            Ok((state.0.clone(), state.1.clone()))
        }

        fn read(&self) -> mb::Result<Snapshot> {
            Ok(self.0.borrow().clone())
        }

        fn query(
            &self,
            key: &str,
            capacity: u32,
            epoch: &str,
            cancel: &dyn Fn() -> bool,
        ) -> mb::Result<mb::RoomSearch> {
            if cancel() || epoch != self.0.borrow().1 {
                return Err("查询已失效".into());
            }
            let mut result = if key == "主楼" && capacity <= 12 {
                room_list(vec![room("A"), room("B")])
            } else {
                mb::RoomSearch::default()
            };
            match self.1.take() {
                Some(QueryEffect::Interrupted) => return Err("网络不可用".into()),
                Some(QueryEffect::CredentialChanged) => {
                    let mut state = self.0.borrow_mut();
                    state.0 = "乙".into();
                    state.1.push('+');
                }
                Some(QueryEffect::Truncated) => result.truncated = true,
                None => {}
            }
            Ok(result)
        }

        fn test_login(
            &self,
            user: &str,
            password: &str,
            cancel: &dyn Fn() -> bool,
        ) -> mb::Result<()> {
            if cancel() {
                Err("登录已取消".into())
            } else if user == "甲"
                && (password == "示例密钥" || (password.is_empty() && self.0.borrow().0 == user))
            {
                Ok(())
            } else {
                Err("凭据不正确".into())
            }
        }

        fn configure(&self, entered: Option<(&str, &str)>) -> mb::Result<()> {
            let mut state = self.0.borrow_mut();
            state.0 = match entered {
                Some((account, "示例密钥")) => account.into(),
                Some(_) => return Err("保存失败".into()),
                None => String::new(),
            };
            state.1.push('+');
            Ok(())
        }

        fn start(&self, form: Form, epoch: &str) -> Result<(), mb::StartError> {
            let mut state = self.0.borrow_mut();
            if epoch != state.1 {
                return Err("账号已切换".into());
            }
            let mut task = Task::default();
            task.id = "appointment".into();
            task.phase = Phase::Running;
            task.form = form;
            task.logs = ["已启动".into()].into();
            state.2 = task;
            Ok(())
        }

        fn stop(&self, id: &str) -> mb::Result<()> {
            let mut state = self.0.borrow_mut();
            if state.2.id != id {
                return Err("任务已切换".into());
            }
            state.2.phase = Phase::Stopped;
            Ok(())
        }

        fn clear_logs(&self, id: &str) -> mb::Result<()> {
            let mut state = self.0.borrow_mut();
            if state.2.id != id {
                return Err("任务已切换".into());
            }
            state.2.logs.clear();
            Ok(())
        }
    }

    fn submitted(ui: &AppWindow, observer: &Observer, action: &str) -> Job {
        let mut requested = None;
        observer.action(ui, action, || false, |job| requested = Some(job));
        requested.unwrap_or_else(|| panic!("未受理操作：{action}"))
    }

    fn search_version(view: &Meeting<'_>, rev: &Revisions, action: &str) -> u64 {
        let Some(Effect::Search(Some(version))) =
            route_action(view, rev, action, PageKey::Meeting, || false, tomorrow)
        else {
            panic!("未受理查询：{action}");
        };
        version
    }

    #[test]
    fn settings_tracks_activity_without_overwriting_credential_edits() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let backend = Offline::with_account("甲");
        {
            let mut state = backend.0.borrow_mut();
            state.2.id = "booking".into();
            state.2.phase = Phase::Waiting;
        }
        let screen = PageKey::Settings;
        let Some(Effect::Page { first, repeat }) =
            route_action(&view, &rev, "page", screen, || false, tomorrow)
        else {
            panic!("设置页未加载");
        };
        let _ = first
            .unwrap()
            .run(&rev, &backend)
            .apply(&view, &rev, screen, tomorrow);
        assert!(view.get_active() && repeat);
        view.set_account("乙".into());
        view.set_password("正在编辑".into());
        view.set_feedback("验证成功".into());
        view.set_error("操作失败".into());
        apply(&view, &rev, Err("读取失败".into()), tomorrow);
        assert_eq!(view.get_poll_error().as_str(), "读取失败");
        backend.0.borrow_mut().2.phase = Phase::Stopped;
        let _ = Job::poll(&view, &rev)
            .unwrap()
            .run(&rev, &backend)
            .apply(&view, &rev, screen, tomorrow);
        assert!(!view.get_active() && view.get_poll_error().is_empty());
        assert_eq!(view.get_account().as_str(), "乙");
        assert_eq!(view.get_password().as_str(), "正在编辑");
        assert_eq!(view.get_feedback().as_str(), "验证成功");
        assert_eq!(view.get_error().as_str(), "操作失败");
    }

    #[test]
    fn stop_is_unavailable_while_saving_credentials() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        view.set_loaded(true);
        view.set_active(true);
        view.set_saving(true);
        assert!(!view.get_can_stop());
        view.set_saving(false);
        assert!(view.get_can_stop());
    }

    #[test]
    fn picker_preserves_accepted_clock_with_outer_spaces() {
        assert_eq!(time_part(" 9:5 ", 0), 9);
        assert_eq!(time_part(" 9:5 ", 1), 5);
    }

    #[test]
    fn navigating_during_a_poll_uses_a_fresh_snapshot_on_the_new_page_only() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let observer = Observer::default();
        let rev = observer.rev.as_ref();
        let backend = Offline::with_account("旧账号");

        ui.set_active_page(PageKey::Meeting);
        ui.set_confirm_kind(1);
        let old = submitted(&ui, &observer, "page").run(rev, &backend);
        backend.0.borrow_mut().0 = "新账号".into();
        ui.set_active_page(PageKey::Settings);
        observer.action(&ui, "page", || false, |_| panic!("旧读取尚未结束"));
        let retry = old
            .apply(&view, rev, ui.get_active_page(), tomorrow)
            .unwrap();
        assert!(!view.get_loaded(), "导航后不能显示旧请求的结果");
        let _ = retry
            .run(rev, &backend)
            .apply(&view, rev, ui.get_active_page(), tomorrow);
        assert_eq!(view.get_saved().as_str(), "新账号");

        {
            let mut state = backend.0.borrow_mut();
            state.0 = "离页后的账号".into();
            state.1 = "replacement".into();
        }
        let before_leaving = Job::poll(&view, rev).unwrap().run(rev, &backend);
        ui.set_active_page(PageKey::Organizer);
        observer.action(&ui, "page", || false, |_| panic!("无关页面不读账号"));
        assert!(before_leaving
            .apply(&view, rev, ui.get_active_page(), tomorrow)
            .is_none());
        assert_eq!(view.get_saved().as_str(), "新账号");
    }

    #[test]
    fn only_latest_room_query_can_replace_the_selection_and_a_draft_clears_it() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let observer = Observer::default();
        let rev = &observer.rev;
        let backend = Offline::with_account("甲");
        ui.set_active_page(PageKey::Meeting);
        let _ = Job::poll(&view, rev).unwrap().run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Meeting,
            tomorrow,
        );
        view.set_specific(true);
        view.set_location(" 主楼 ".into());
        view.set_people("12".into());
        let obsolete = search_version(&view, rev, "filter");
        observer.action(&ui, "filter", || false, |_| panic!("筛选应等待防抖"));
        let latest = rev.search.load(Ordering::Relaxed);
        assert!(Job::search(&view, rev, obsolete).is_none());
        #[cfg(windows)]
        assert!(observer.active(), "退出必须处理尚未发出的查询");
        let query = Job::search(&view, rev, latest).unwrap();
        let outstanding = query.foreground(rev);
        let completion = query.run(rev, &backend);
        assert!(rev.has_worker(), "退出仍须等待已发出的查询");
        drop(outstanding);
        let _ = completion.apply(&view, rev, PageKey::Meeting, tomorrow);
        assert_eq!(view.get_rooms().row_count(), 2);
        change_selection(&view, 1, true);

        let version = search_version(&view, rev, "query");
        let refresh = Job::search(&view, rev, version).unwrap().run(rev, &backend);
        let _ = refresh.apply(&view, rev, PageKey::Meeting, tomorrow);
        assert_eq!(
            choices(view.get_rooms().iter()),
            BTreeSet::from(["B".into()])
        );

        let version = search_version(&view, rev, "query");
        let stale = Job::search(&view, rev, version).unwrap().run(rev, &backend);
        observer.action(&ui, "new", || false, |_| panic!("新草稿不提交任务"));
        let _ = stale.apply(&view, rev, PageKey::Meeting, tomorrow);
        assert!(view.get_fresh() && !view.get_querying());
        assert_eq!(view.get_rooms().row_count(), 0);
        #[cfg(windows)]
        assert!(!observer.active(), "草稿重置后不应继续等待旧查询");

        observer.action(&ui, "query", || true, |_| panic!("暂停时不提交查询"));
        observer.action(&ui, "unknown", || false, |_| panic!("忽略未知操作"));
        ui.set_active_page(PageKey::Organizer);
        observer.action(&ui, "start", || false, |_| panic!("无关页面不能提交预约"));
        assert!(!view.get_pending() && !view.get_querying());
    }

    #[test]
    fn same_filter_refresh_can_recover_selection_but_cannot_start_while_failed() {
        let ui = model();
        let v = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let backend = Offline::with_account("甲");
        apply(&v, &rev, backend.read(), tomorrow);
        v.set_specific(true);
        v.set_location("主楼".into());
        v.set_people("8".into());
        let refresh = || {
            let version = search_version(&v, &rev, "query");
            let _ = Job::search(&v, &rev, version)
                .unwrap()
                .run(&rev, &backend)
                .apply(&v, &rev, PageKey::Meeting, tomorrow);
        };

        refresh();
        change_selection(&v, 0, true);
        backend.1.set(Some(QueryEffect::Interrupted));
        refresh();
        assert!(v.get_error().contains("网络不可用"));
        assert!(!v.get_querying());
        assert!(begin_booking(&v, &rev, BookingAction::Start, || 0).is_none());

        backend.1.set(Some(QueryEffect::Truncated));
        refresh();
        assert!(v.get_scope_limited());
        assert_eq!(choices(v.get_rooms().iter()), BTreeSet::from(["A".into()]));
    }

    #[test]
    fn room_result_from_before_a_credential_change_is_never_displayed() {
        let ui = model();
        let v = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let backend = Offline::with_account("甲");
        apply(&v, &rev, backend.read(), tomorrow);
        v.set_specific(true);
        v.set_location("主楼".into());
        v.set_people("8".into());

        backend.1.set(Some(QueryEffect::CredentialChanged));
        let version = search_version(&v, &rev, "query");
        let completion = Job::search(&v, &rev, version).unwrap().run(&rev, &backend);
        let _ = completion.apply(&v, &rev, PageKey::Meeting, tomorrow);
        assert_eq!(v.get_rooms().row_count(), 0);
        assert_eq!(v.get_selected(), 0);

        apply(&v, &rev, backend.read(), tomorrow);
        assert_eq!(v.get_saved().as_str(), "乙");
        v.set_saving(true);
        assert!(prepare_search(&v, &rev, false, true).is_none() && !v.get_querying());
        v.set_saving(false);
        let version = search_version(&v, &rev, "query");
        let completion = Job::search(&v, &rev, version).unwrap().run(&rev, &backend);
        let _ = completion.apply(&v, &rev, PageKey::Meeting, tomorrow);
        assert_eq!(v.get_rooms().row_count(), 2);
    }

    #[test]
    fn reopening_an_active_appointment_shows_the_locked_room_labels_without_search() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let backend = Offline::with_account("甲");
        apply(&view, &rev, backend.read(), tomorrow);
        view.set_specific(true);
        view.set_location("主楼".into());
        view.set_people("8".into());
        rows(
            &view,
            vec![MeetingRoom {
                key: "A".into(),
                name: "东楼很长的会议室甲".into(),
                chosen: true,
                ..Default::default()
            }],
        );
        let form = form(&view, 0).unwrap();
        assert_eq!(form.selection, Some(BTreeSet::from(["A".into()])));
        backend.start(form, "epoch").unwrap();

        let reopened = model();
        let view = reopened.global::<Meeting<'_>>();
        apply(&view, &Revisions::default(), backend.read(), tomorrow);
        assert!(view.get_active() && view.get_specific());
        assert_eq!(view.get_locked_rooms().as_str(), "东楼很长的会议室甲");
        assert!(!view.get_querying());
        assert_eq!(view.get_rooms().row_count(), 0);
    }

    #[test]
    fn editing_credentials_discards_old_login_and_saving_updates_the_visible_account() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let observer = Observer::default();
        let rev = observer.rev.as_ref();
        let backend = Offline::with_account("旧账号");
        ui.set_active_page(PageKey::Settings);
        let _ = submitted(&ui, &observer, "page").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Settings,
            tomorrow,
        );
        view.set_account("甲".into());
        view.set_password("示例密钥".into());
        let test = submitted(&ui, &observer, "test").run(rev, &backend);
        view.set_password("错误密码".into());
        observer.action(&ui, "credentials", || false, |_| panic!("编辑不应提交凭据"));
        let _ = test.apply(&view, rev, PageKey::Settings, tomorrow);
        assert!(!view.get_testing() && view.get_feedback().is_empty());

        let _ = submitted(&ui, &observer, "test").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Settings,
            tomorrow,
        );
        assert_eq!(view.get_feedback().as_str(), "凭据不正确");
        view.set_password("示例密钥".into());
        let save = submitted(&ui, &observer, "save");
        assert!(Job::poll(&view, rev).is_none(), "保存时不能读旧凭据");
        let _ = save
            .run(rev, &backend)
            .apply(&view, rev, PageKey::Settings, tomorrow);
        assert_eq!(view.get_saved().as_str(), "甲");
        assert_eq!(view.get_feedback().as_str(), "已保存");
        assert!(view.get_password().is_empty() && !view.get_saving());

        let _ = submitted(&ui, &observer, "test").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Settings,
            tomorrow,
        );
        assert_eq!(view.get_feedback().as_str(), "验证成功");
        view.set_password("草稿密码".into());
        observer.action(&ui, "password", || false, |_| panic!("编辑不发起登录"));
        view.set_password("".into());
        observer.action(&ui, "password", || false, |_| panic!("清空不发起登录"));
        observer.action(&ui, "test", || false, |_| panic!("主动清空不能复用旧密码"));
        assert_eq!(view.get_feedback().as_str(), "请输入密码");
        assert!(!view.get_testing());

        view.set_password("草稿密码".into());
        let _ = submitted(&ui, &observer, "clear").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Settings,
            tomorrow,
        );
        assert!(view.get_saved().is_empty() && view.get_password().is_empty());
        assert_eq!(view.get_feedback().as_str(), "已清除");
    }

    #[test]
    fn appointment_commands_refresh_status_and_do_not_clear_other_task_history() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let observer = Observer::default();
        let rev = observer.rev.as_ref();
        let backend = Offline::with_account("甲");
        ui.set_active_page(PageKey::Meeting);
        let _ = Job::poll(&view, rev).unwrap().run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Meeting,
            tomorrow,
        );
        date(&view, mb::tomorrow());
        view.set_location("主楼".into());
        view.set_people("8".into());
        view.set_interval("3".into());
        view.set_topic("评审".into());
        ui.set_confirm_kind(1);
        observer.action(
            &ui,
            "start",
            || false,
            |_| panic!("确认框打开时不能启动预约"),
        );
        assert!(!view.get_pending());
        assert_eq!(view.get_topic().as_str(), "评审");

        ui.set_confirm_kind(0);
        let start = submitted(&ui, &observer, "start");
        view.set_topic("未提交的编辑".into());
        observer.action(
            &ui,
            "erase",
            || false,
            |_| panic!("启动未完成时不得清空历史"),
        );
        let _ = start
            .run(rev, &backend)
            .apply(&view, rev, PageKey::Meeting, tomorrow);
        assert!(view.get_active() && !view.get_pending());
        assert_eq!(view.get_topic().as_str(), "评审");
        assert_eq!(view.get_logs().as_str(), "已启动");

        let obsolete = submitted(&ui, &observer, "erase");
        backend.0.borrow_mut().2.id = "replacement".into();
        let _ = obsolete
            .run(rev, &backend)
            .apply(&view, rev, PageKey::Meeting, tomorrow);
        assert_eq!(view.get_task_id().as_str(), "replacement");
        assert_eq!(view.get_logs().as_str(), "已启动");
        assert_eq!(view.get_error().as_str(), "任务已切换");

        let _ = submitted(&ui, &observer, "stop").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Meeting,
            tomorrow,
        );
        assert!(!view.get_active() && !view.get_pending());
        assert_eq!(view.get_logs().as_str(), "已启动");
        let _ = submitted(&ui, &observer, "erase").run(rev, &backend).apply(
            &view,
            rev,
            PageKey::Meeting,
            tomorrow,
        );
        assert!(view.get_logs().is_empty() && view.get_error().is_empty());
    }

    #[test]
    fn polling_restores_saved_appointment_but_does_not_discard_pending_edits() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        view.set_password("未保存".into());
        view.set_feedback("旧反馈".into());
        view.set_querying(true);
        view.set_testing(true);

        let mut task = Task::default();
        task.id = "a".into();
        task.phase = Phase::Stopping;
        task.form = input()
            .parse(0, || Some(BTreeSet::from(["旧房间".into()])))
            .unwrap();
        task.logs = ["正在停止".into()].into();
        let snapshot = read_snapshot(
            || Ok(("已保存".into(), "epoch".into())),
            || Ok(task.clone()),
        );
        apply(&view, &rev, snapshot, tomorrow);
        assert!(view.get_loaded());
        assert!(!view.get_querying() && !view.get_testing());
        assert!(view.get_password().is_empty() && view.get_feedback().is_empty());
        assert_eq!(view.get_account().as_str(), "已保存");
        assert!(view.get_stopping() && view.get_active() && view.get_specific());
        assert!(!view.get_success() && !view.get_all_chosen());
        assert_eq!(view.get_logs().as_str(), "正在停止");
        assert_eq!(
            (view.get_year(), view.get_month(), view.get_day()),
            (2028, 2, 29)
        );
        let restored = form(&view, 0).unwrap();
        assert_eq!(
            restored.selection,
            Some(BTreeSet::new()),
            "旧任务的房间须重新查询"
        );
        assert_eq!(restored.from, "09:05");

        view.set_password("正在编辑".into());
        view.set_location("新地点".into());
        task.phase = Phase::Stopped;
        apply(
            &view,
            &rev,
            Ok(("已保存".into(), "epoch".into(), task)),
            tomorrow,
        );
        assert!(!view.get_stopping() && !view.get_active());
        assert_eq!(view.get_location().as_str(), "新地点");
        assert_eq!(view.get_password().as_str(), "正在编辑");
        assert!(view.get_error().contains("重新勾选"));
        let snapshot = read_snapshot(
            || Err("读取账号失败".into()),
            || panic!("没有账号上下文不读任务"),
        );
        apply(&view, &rev, snapshot, tomorrow);
        assert_eq!(view.get_poll_error().as_str(), "读取账号失败");
        assert!(view.get_error().contains("重新勾选"));
        assert!(view.get_feedback().is_empty());
        assert_eq!(view.get_location().as_str(), "新地点");
    }

    #[test]
    fn leaving_the_credentials_page_discards_secret_and_ignores_in_flight_test() {
        let ui = model();
        let observer = wire(&ui);
        let view = ui.global::<Meeting<'_>>();
        let rev = observer.rev.as_ref();
        view.set_saved("已保存账号".into());
        view.set_account("草稿账号".into());
        view.set_password("草稿密码".into());

        let Some(CredentialWork::Test(serial)) = prepare_credentials(&view, rev, "test") else {
            panic!("应当开始验证");
        };
        finish_login(&view, rev, serial, Ok(()));
        assert_eq!(view.get_feedback().as_str(), "验证成功");

        let Some(CredentialWork::Test(serial)) = prepare_credentials(&view, rev, "test") else {
            panic!("应当再次开始验证");
        };
        assert!(view.get_testing());
        view.invoke_action("page".into());
        finish_login(&view, rev, serial, Err("过期反馈".into()));
        assert!(!view.get_testing());
        assert!(view.get_password().is_empty() && view.get_feedback().is_empty());
        assert_eq!(view.get_account().as_str(), "已保存账号");
    }

    #[test]
    fn changing_filters_invalidates_the_old_room_list_and_a_new_draft_preserves_location() {
        let ui = model();
        let _observer = wire(&ui);
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        view.set_specific(true);
        view.set_location("  主楼 ".into());
        view.set_people(" 12 ".into());
        view.set_epoch("e".into());
        view.set_saved("甲".into());
        let first = prepare_search(&view, &rev, false, false).unwrap();
        finish_search(
            &view,
            &rev,
            first,
            PageKey::Meeting,
            &BTreeSet::new(),
            Ok(room_list(vec![room("A"), room("B")])),
        );
        view.invoke_choose(1, true);
        assert_eq!(view.get_selected(), 1);
        let request = SearchInput::new(&view);
        assert_eq!(
            (
                request.key.as_str(),
                request.capacity,
                request.epoch.as_str()
            ),
            ("主楼", 12, "e")
        );
        assert_eq!(request.selected, BTreeSet::from(["B".into()]));

        let latest = prepare_search(&view, &rev, true, false).unwrap();
        assert_eq!(view.get_rooms().row_count(), 0);
        finish_search(
            &view,
            &rev,
            first,
            PageKey::Meeting,
            &BTreeSet::new(),
            Ok(room_list(vec![room("A")])),
        );
        assert!(view.get_querying());
        finish_search(
            &view,
            &rev,
            latest,
            PageKey::Meeting,
            &BTreeSet::new(),
            Err("网络不可用".into()),
        );
        assert_eq!(view.get_error().as_str(), "网络不可用");
        assert!(!view.get_querying());

        view.set_immediate(true);
        view.set_topic("旧主题".into());
        new_draft(&view, &rev, tomorrow);
        assert!(view.get_fresh() && !view.get_specific() && !view.get_immediate());
        assert!(view.get_error().is_empty() && view.get_topic().is_empty());
        assert_eq!(view.get_date().as_str(), "2028-06-12");
        assert_eq!(view.get_location().as_str(), "  主楼 ");
        assert!(prepare_search(&view, &rev, false, false).is_none());
    }

    #[test]
    fn invalid_room_conditions_wait_for_valid_input_before_querying() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let observer = Observer::default();
        let rev = &observer.rev;
        ui.set_active_page(PageKey::Meeting);
        view.set_specific(true);
        view.set_location("  ".into());
        view.set_people("10".into());
        view.set_epoch("e".into());
        view.set_saved("甲".into());

        observer.action(
            &ui,
            "specific",
            || false,
            |_| panic!("无效条件不应提交筛选查询"),
        );
        assert!(!view.get_querying());
        assert!(
            view.get_form_errors().location.is_empty(),
            "只勾选指定会议室不应立即报错"
        );
        observer.action(
            &ui,
            "query",
            || false,
            |_| panic!("无效条件不应提交手动查询"),
        );
        assert_eq!(view.get_form_errors().location.as_str(), "请填写会议地点");
        assert!(view.get_error().is_empty());
        assert_eq!(view.get_location().as_str(), "  ");
        assert!(!view.get_querying());

        view.set_location("主楼".into());
        view.set_people("0".into());
        observer.action(
            &ui,
            "filter",
            || false,
            |_| panic!("无效人数不应提交筛选查询"),
        );
        assert!(!view.get_querying());
        assert!(view.get_error().is_empty());
        assert_eq!(view.get_form_errors().people.as_str(), "最少人数须为正整数");
        observer.action(
            &ui,
            "query",
            || false,
            |_| panic!("无效人数不应提交手动查询"),
        );
        assert_eq!(view.get_form_errors().people.as_str(), "最少人数须为正整数");
        assert!(view.get_form_errors().location.is_empty());

        view.set_people(" 12 ".into());
        view.set_start_time("无效".into());
        view.set_interval("-1".into());
        let version = search_version(&view, rev, "filter");
        assert!(view.get_querying(), "查房不校验预约时间和间隔");
        assert_eq!(view.get_form_errors(), Default::default());
        finish_search(
            &view,
            rev,
            version,
            PageKey::Meeting,
            &BTreeSet::new(),
            Ok(room_list(vec![room("A")])),
        );
        assert_eq!(view.get_rooms().row_count(), 1);
        change_selection(&view, 0, true);
        assert_eq!(view.get_selected(), 1);

        view.set_location("".into());
        observer.action(
            &ui,
            "filter",
            || false,
            |_| panic!("无效条件不应提交筛选查询"),
        );
        assert!(!view.get_querying());
        assert!(view.get_error().is_empty());
        assert_eq!(view.get_rooms().row_count(), 0);
        assert_eq!(view.get_selected(), 0);
    }

    #[test]
    fn room_queries_without_an_account_do_not_launch() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        view.set_specific(true);
        view.set_location("主楼".into());

        assert!(prepare_search(&view, &rev, true, false).is_none());
        assert!(prepare_search(&view, &rev, false, true).is_none());
        assert!(!view.get_querying());
        assert_eq!(view.get_form_errors(), Default::default());
    }

    #[test]
    fn appointment_errors_stay_with_the_draft_until_their_fields_are_corrected() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let at = tomorrow()
            .pred_opt()
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        view.set_location(" ".into());
        view.set_people("0".into());
        view.set_date("2028-02-30".into());
        view.set_start_time("24:00".into());
        view.set_end_time("9:60".into());
        view.set_interval("-1".into());
        view.set_topic("草稿主题".into());

        assert!(begin_booking(&view, &rev, BookingAction::Start, || at).is_none());
        let errors = view.get_form_errors();
        assert_eq!(errors.location.as_str(), "请填写会议地点");
        assert_eq!(errors.people.as_str(), "最少人数须为正整数");
        assert_eq!(errors.date.as_str(), "会议日期无效");
        assert!(errors.start_time.as_str().starts_with("开始时间"));
        assert!(errors.end_time.as_str().starts_with("结束时间"));
        assert_eq!(errors.interval.as_str(), "轮询间隔须为正整数");
        assert!(view.get_error().is_empty() && !view.get_pending());
        assert_eq!(view.get_date().as_str(), "2028-02-30");
        assert_eq!(view.get_end_time().as_str(), "9:60");

        view.set_start_time("25:00".into());
        refresh_appointment_errors(&view, at);
        assert_eq!(view.get_form_errors(), errors);
        pick_date(&view, 2028, 6, 12);
        view.set_start_time("11:00".into());
        view.set_end_time("10:00".into());
        view.set_interval("5".into());
        refresh_appointment_errors(&view, at);

        let errors = view.get_form_errors();
        assert!(errors.date.is_empty() && errors.start_time.is_empty() && errors.interval.is_empty());
        assert_eq!(errors.end_time.as_str(), "结束时间须晚于当天的开始时间");
        assert_eq!(errors.people.as_str(), "最少人数须为正整数");

        view.set_start_time("9".into());
        refresh_appointment_errors(&view, at);
        assert!(view.get_form_errors().end_time.is_empty());
        view.set_location(" 主楼 ".into());
        view.set_people("12".into());
        prepare_search(&view, &rev, true, false);
        let Some(BookingRequest::Start(form)) =
            begin_booking(&view, &rev, BookingAction::Start, || at)
        else {
            panic!("更正字段后应允许启动");
        };
        assert_eq!(view.get_form_errors(), Default::default());
        assert_eq!(form.topic, "草稿主题");
        assert_eq!(form.keyword, "主楼");
        assert_eq!(view.get_location().as_str(), " 主楼 ");
        assert_eq!(view.get_start_time().as_str(), "9");
    }

    #[test]
    fn an_elapsed_appointment_start_is_reported_on_start_time_only() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        apply(
            &view,
            &rev,
            Ok(("甲".into(), "epoch".into(), Task::default())),
            tomorrow,
        );
        let at = tomorrow()
            .and_hms_opt(1, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        view.set_location("主楼".into());
        view.set_topic("保留我".into());
        let request = begin_booking(&view, &rev, BookingAction::Start, || at - 1).unwrap();
        let (outcome, snapshot) = execute_booking(
            request,
            "epoch",
            |form, _| {
                Err(mb::StartError::Schedule(mb::schedule_errors(
                    &form.date, &form.from, &form.to, at,
                )))
            },
            |_| panic!("启动不会停止预约"),
            |_| panic!("启动不会清除历史"),
            || Ok(("甲".into(), "epoch".into(), Task::default())),
        );
        finish_booking(&view, &rev, snapshot, outcome, tomorrow);
        assert_eq!(view.get_topic().as_str(), "保留我");
        assert!(view.get_error().is_empty());
        assert_eq!(
            view.get_form_errors().start_time.as_str(),
            "会议开始时间已到，请重新选择"
        );
        assert!(begin_booking(&view, &rev, BookingAction::Start, || at).is_none());
        assert_eq!(
            view.get_form_errors().start_time.as_str(),
            "会议开始时间已到，请重新选择"
        );
        assert!(view.get_form_errors().date.is_empty() && !view.get_pending());
        pick_date(&view, 2028, 6, 13);
        refresh_appointment_errors(&view, at);
        assert!(view.get_form_errors().start_time.is_empty());
    }

    #[test]
    fn failed_command_refreshes_task_state_without_hiding_operation_error() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        view.set_people("-1".into());
        assert!(begin_booking(&view, &rev, BookingAction::Start, || 0).is_none());
        assert_eq!(view.get_form_errors().people.as_str(), "最少人数须为正整数");
        assert!(!view.get_pending());

        let request = begin_booking(&view, &rev, BookingAction::Stop, || 0).unwrap();
        assert!(view.get_pending());
        assert!(begin_booking(&view, &rev, BookingAction::Erase, || 0).is_none());
        let stop_attempted = std::cell::Cell::new(false);
        let (outcome, snapshot) = execute_booking(
            request,
            "booked",
            |_, _| panic!("停止不能创建新预约"),
            |id| {
                assert_eq!(id, "booked");
                stop_attempted.set(true);
                Err("无法停止".into())
            },
            |_| panic!("停止不可清空记录"),
            || {
                assert!(stop_attempted.get(), "必须在后台操作完成后读快照");
                Err("快照读取失败".into())
            },
        );
        finish_booking(&view, &rev, snapshot, outcome, tomorrow);
        assert!(!view.get_pending());
        assert_eq!(view.get_poll_error().as_str(), "快照读取失败");
        assert_eq!(view.get_error().as_str(), "无法停止");
    }

    #[test]
    fn starting_a_booking_preserves_reviewed_form_and_reports_epoch_rejection() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let mut task = Task::default();
        task.id = "draft".into();
        task.form = input().parse(0, || None).unwrap();
        apply(
            &view,
            &rev,
            Ok(("账号".into(), "epoch".into(), task.clone())),
            tomorrow,
        );
        let request = begin_booking(&view, &rev, BookingAction::Start, || 0).unwrap();
        let (outcome, snapshot) = execute_booking(
            request,
            "epoch",
            |form, version| {
                assert_eq!(form.date, "2028-02-29");
                assert_eq!(form.capacity, 8);
                assert_eq!(version, "epoch");
                Err("账号已切换".into())
            },
            |_| panic!("开始不能停止预约"),
            |_| panic!("开始不能清除历史"),
            || Ok(("新账号".into(), "new".into(), task)),
        );
        finish_booking(&view, &rev, snapshot, outcome, tomorrow);
        assert_eq!(view.get_account().as_str(), "新账号");
        assert_eq!(view.get_error().as_str(), "账号已切换");
        assert!(!view.get_pending() && !view.get_active());
    }

    #[test]
    fn erasing_history_refreshes_the_active_reservation_without_resetting_it() {
        let ui = model();
        let view = ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let mut task = Task::default();
        task.id = "booked".into();
        task.form = input().parse(0, || None).unwrap();
        task.phase = Phase::Running;
        task.logs = ["旧历史".into()].into();
        apply(
            &view,
            &rev,
            Ok(("账号".into(), "epoch".into(), task.clone())),
            tomorrow,
        );
        let request = begin_booking(&view, &rev, BookingAction::Erase, || 0).unwrap();
        let erased = std::cell::Cell::new(false);
        let (outcome, snapshot) = execute_booking(
            request,
            "booked",
            |_, _| panic!("清除历史不能重新启动"),
            |_| panic!("清除历史不能停止任务"),
            |id| {
                assert_eq!(id, "booked");
                erased.set(true);
                Ok(())
            },
            || {
                assert!(erased.get());
                task.logs.clear();
                Ok(("账号".into(), "epoch".into(), task))
            },
        );
        finish_booking(&view, &rev, snapshot, outcome, tomorrow);
        assert!(view.get_active());
        assert_eq!(view.get_task_id().as_str(), "booked");
        assert!(view.get_logs().is_empty());
        assert!(!view.get_pending());
    }

    fn input() -> FormInput<'static> {
        FormInput {
            location: "  研发中心  ",
            people: " 8 ",
            date: "2028-02-29",
            start_time: "09:05",
            end_time: "10:30",
            topic: "  待定  ",
            interval: " 3 ",
            unit: 1,
            immediate: true,
        }
    }

    fn shown(id: &str) -> ShownTask<'_> {
        ShownTask {
            loaded: true,
            id,
            fresh: false,
            active: false,
            specific: false,
            logs: "",
        }
    }

    #[test]
    fn appointment_form_does_not_erase_the_distinction_between_any_and_no_rooms() {
        let mut form = input().parse(0, || Some(BTreeSet::new())).unwrap();
        assert_eq!(form.keyword, "研发中心");
        assert_eq!((form.capacity, form.interval), (8, 3));
        assert!(form.minutes && form.immediate);
        assert_eq!(
            (form.date.as_str(), form.from.as_str(), form.to.as_str()),
            ("2028-02-29", "09:05", "10:30")
        );
        assert_eq!(form.topic, "  待定  ");
        assert_eq!(form.selection.take(), Some(BTreeSet::new()));

        let selected = BTreeSet::from(["room-2".into()]);
        assert_eq!(
            input().parse(0, || Some(selected.clone())).unwrap().selection,
            Some(selected)
        );
        let form = FormInput {
            unit: 0,
            immediate: false,
            ..input()
        }
        .parse(0, || None)
        .unwrap();
        assert!(form.selection.is_none());
        assert!(!form.minutes && !form.immediate);
    }

    #[test]
    fn editable_number_errors_do_not_start_an_appointment() {
        for people in ["", "-1", "1.5", "4294967296"] {
            let result =
                FormInput { people, ..input() }.parse(0, || panic!("人数错误时不取选中的会议室"));
            assert_eq!(result.err().unwrap().people.as_str(), "最少人数须为正整数");
        }
        let result = FormInput {
            interval: "-2",
            ..input()
        }
        .parse(0, || panic!("间隔错误时不取选中的会议室"));
        assert_eq!(result.err().unwrap().interval.as_str(), "轮询间隔须为正整数");
    }

    #[test]
    fn refresh_preserves_room_selection_by_id_not_by_order_or_name() {
        let previous = BTreeSet::from(["11".into(), "missing".into()]);
        let (mut rooms, error, truncated) = search_result(
            &previous,
            Ok(room_list(vec![
                mb::Room {
                    id: serde_json::json!("room-2"),
                    name: "同名会议室".into(),
                    capacity: 9,
                    advance: None,
                    limit: None,
                },
                mb::Room {
                    id: serde_json::json!(11),
                    name: "同名会议室".into(),
                    capacity: 12,
                    advance: Some(3),
                    limit: Some(90),
                },
            ])),
        )
        .unwrap();
        assert!(error.is_empty() && !truncated);
        assert_eq!(selection_summary(&rooms), (false, 1));
        assert!(!rooms[0].chosen);
        assert_eq!(rooms[0].duration.as_str(), "—");
        assert_eq!(rooms[0].advance.as_str(), "—");
        assert_eq!(rooms[1].capacity.as_str(), "12 人");
        assert_eq!(rooms[1].advance.as_str(), "3 天");
        assert_eq!(rooms[1].duration.as_str(), "90 分钟");
        assert_eq!(choices(rooms.clone()), BTreeSet::from(["11".into()]));

        choose(&mut rooms, 99, true);
        assert_eq!(selection_summary(&rooms), (false, 1));
        choose(&mut rooms, 0, true);
        assert_eq!(selection_summary(&rooms), (true, 2));
        choose(&mut rooms, -1, false);
        assert_eq!(selection_summary(&rooms), (false, 0));
        choose(&mut rooms, -1, true);
        assert_eq!(
            choices(rooms),
            BTreeSet::from(["11".into(), "room-2".into()])
        );

        let (rooms, message, truncated) =
            search_result(&previous, Ok(mb::RoomSearch::default())).unwrap();
        assert!(!truncated);
        assert_eq!(selection_summary(&rooms), (false, 0));
        assert_eq!(message, "没有匹配的会议室");
        assert_eq!(
            search_result(&previous, Err("登录过期".into()))
                .err()
                .as_deref(),
            Some("登录过期")
        );
    }

    #[test]
    fn restoring_terminal_task_requires_reselection_only_for_specific_unsuccessful_booking() {
        let mut task = Task::default();
        task.id = "a".into();
        task.form = input()
            .parse(0, || Some(BTreeSet::from(["old".into()])))
            .unwrap();
        task.logs = ["最新结果".into(), "之前结果".into()].into();
        task.phase = Phase::Failed;
        task.message = "额度不足".into();
        task.rounds = 3;

        let update = task_update(shown("older"), &task);
        assert!(update.changed && update.reselect);
        assert!(!update.active);
        let (form, date) = update.restore.unwrap();
        assert_eq!(form.keyword, "研发中心");
        assert_eq!(date.unwrap().to_string(), "2028-02-29");
        let (successful, label) = update.outcome.unwrap();
        assert!(!successful);
        assert!(label.contains("额度不足") && label.contains("3 轮"));
        assert_eq!(update.logs.as_deref(), Some("最新结果\n之前结果"));

        task.form.date = "损坏的日期".into();
        assert!(task_update(shown("older"), &task)
            .restore
            .unwrap()
            .1
            .is_none());
        let mut current = shown("a");
        current.active = true;
        current.specific = true;
        current.logs = "最新结果\n之前结果";
        let update = task_update(current, &task);
        assert!(update.reselect, "运行中转为失败时提醒重新选房");
        assert!(update.restore.is_none() && update.logs.is_none());
        task.phase = Phase::Confirmed;
        let update = task_update(shown("older"), &task);
        assert!(!update.reselect);
        assert!(update.outcome.unwrap().0);
    }

    #[test]
    fn a_poll_for_the_same_task_does_not_restore_a_new_draft() {
        let mut task = Task::default();
        task.phase = Phase::Stopping;
        task.id = "a".into();
        let update = task_update(shown("a"), &task);
        assert!(update.active && update.stopping);
        assert!(!update.reselect);
        let update = task_update(
            ShownTask {
                fresh: true,
                ..shown("a")
            },
            &task,
        );
        assert!(!update.changed);
        assert!(update.restore.is_none() && update.outcome.is_none());
        let empty_task = Task::default();
        let update = task_update(shown("a"), &empty_task);
        assert!(update.changed);
        assert!(update.restore.is_none() && update.outcome.is_none());
        assert!(!update.active && !update.reselect);
    }

    #[test]
    fn date_and_time_pickers_handle_invalid_calendar_values_and_time_bounds() {
        let ui = model();
        let _observer = wire(&ui);
        let view = ui.global::<Meeting<'_>>();
        view.invoke_set_date(2028, 2, 29);
        assert_eq!(view.get_date().as_str(), "2028-02-29");
        assert_eq!(
            (view.get_year(), view.get_month(), view.get_day()),
            (2028, 2, 29)
        );
        for (year, month, day) in [(2027, 2, 29), (2028, -1, 1), (2028, 1, -1), (2028, 13, 1)] {
            view.invoke_set_date(year, month, day);
            assert_eq!(view.get_date().as_str(), "2028-02-29");
            assert_eq!(
                (view.get_year(), view.get_month(), view.get_day()),
                (2028, 2, 29)
            );
        }
        assert_eq!(view.invoke_part("25:61".into(), 0), 23);
        assert_eq!(view.invoke_part("25:61".into(), 1), 59);
        assert_eq!(view.invoke_part("07:08".into(), 0), 7);
        assert_eq!(view.invoke_part("07:08".into(), 1), 8);
        assert_eq!(view.invoke_part("-2:xx".into(), 0), 0);
        assert_eq!(view.invoke_part("-2:xx".into(), 1), 0);
        assert_eq!(view.invoke_part("9".into(), 1), 0);
    }

    #[test]
    fn polling_after_status_change_is_retried_only_for_the_relevant_page() {
        let rev = Revisions::default();
        assert!(rev.begin_poll(true, false).is_none());
        assert!(rev.begin_poll(false, true).is_none());
        let first = rev.begin_poll(false, false).unwrap();
        assert!(rev.begin_poll(false, false).is_none());
        rev.invalidate_status();
        assert!(matches!(
            rev.finish_poll(first, PageKey::Settings),
            PollResult::Retry
        ));
        let second = rev.begin_poll(false, false).unwrap();
        assert!(matches!(
            rev.finish_poll(second, PageKey::Meeting),
            PollResult::Apply
        ));
        let third = rev.begin_poll(false, false).unwrap();
        rev.invalidate_status();
        assert!(matches!(
            rev.finish_poll(third, PageKey::Organizer),
            PollResult::Ignore
        ));
    }

    #[test]
    fn booking_waits_for_account_updates_but_stop_does_not_depend_on_edit_fields() {
        for (pending, saving) in [(true, false), (false, true)] {
            let request = prepare_booking(BookingAction::Start, pending, saving, || {
                panic!("忙时不读取预约表单")
            });
            assert!(matches!(request, Ok(None)));
        }
        let request = prepare_booking(BookingAction::Start, false, false, || {
            Err(MeetingFormErrors {
                people: "最少人数须为正整数".into(),
                ..Default::default()
            })
        });
        assert!(matches!(request, Err(error) if error.people.as_str() == "最少人数须为正整数"));
        let request = prepare_booking(BookingAction::Start, false, false, || {
            input().parse(0, || None)
        });
        assert!(matches!(request, Ok(Some(BookingRequest::Start(form))) if form.capacity == 8));
        let request = prepare_booking(BookingAction::Stop, false, false, || {
            panic!("不完整的草稿不能阻止停止")
        });
        assert!(matches!(request, Ok(Some(BookingRequest::Stop))));
        let request = prepare_booking(BookingAction::Erase, false, false, || {
            panic!("清历史不验证预约表单")
        });
        assert!(matches!(request, Ok(Some(BookingRequest::Erase))));
    }

    #[test]
    fn credential_changes_report_success_only_after_refreshing_account_state() {
        let entered = ("测试账号", "示例");
        let (result, notice) = configure_account(
            Some(entered),
            |pair| {
                assert_eq!(pair, Some(entered));
                Ok(())
            },
            || Ok((entered.0.into(), "新版本".into())),
        );
        assert_eq!(notice, Some("已保存"));
        assert_eq!(result.unwrap().1, "新版本");

        let (result, notice) = configure_account(
            None,
            |pair| {
                assert!(pair.is_none(), "清除不可重复保存输入凭据");
                Ok(())
            },
            || Ok((String::new(), "已移除".into())),
        );
        assert_eq!(notice, Some("已清除"));
        assert!(result.unwrap().0.is_empty());

        let (result, notice) = configure_account(
            Some(entered),
            |_| Err("写入失败".into()),
            || panic!("保存失败不刷新"),
        );
        assert_eq!(result.err().as_deref(), Some("写入失败"));
        assert!(notice.is_none());
        let (result, notice) =
            configure_account(Some(entered), |_| Ok(()), || Err("读取失败".into()));
        assert_eq!(result.err().as_deref(), Some("读取失败"));
        assert!(notice.is_none());
    }

    #[test]
    fn dropping_observer_rejects_old_results_without_cancelling_exit_accounting() {
        let observer = Observer::default();
        let rev = Arc::clone(&observer.rev);
        let search = Foreground::new(&rev);
        let login = Foreground::new(&rev);
        let query_version = rev.search.load(Ordering::Relaxed);
        let login_version = rev.login.load(Ordering::Relaxed);
        assert!(rev.accepts_search(query_version, PageKey::Meeting));
        assert!(!rev.accepts_search(query_version, PageKey::Settings));
        assert_eq!(
            rev.login_feedback(login_version, Ok(())).as_deref(),
            Some("验证成功")
        );
        assert_eq!(
            rev.login_feedback(login_version, Err("过期".into()))
                .as_deref(),
            Some("过期")
        );
        drop(observer);
        assert!(!rev.accepts_search(query_version, PageKey::Meeting));
        assert!(rev.login_feedback(login_version, Ok(())).is_none());
        drop(search);
        assert!(rev.has_worker(), "退出仍须等待另一个前台操作");
        drop(login);
        assert!(!rev.has_worker());
    }

    #[cfg(windows)]
    #[test]
    fn preparing_to_exit_cancels_pending_room_search_but_waits_for_in_flight_work() {
        let ui = model();
        let observer = Observer::default();
        let view = ui.global::<Meeting<'_>>();
        ui.set_active_page(PageKey::Meeting);
        view.set_specific(true);
        view.set_location("主楼".into());
        view.set_people("8".into());
        view.set_epoch("epoch".into());
        view.set_saved("甲".into());
        let version = search_version(&view, &observer.rev, "query");
        let job = Job::search(&view, &observer.rev, version).unwrap();
        let worker = job.foreground(&observer.rev);
        let response = job.run(&observer.rev, &Offline::with_account("甲"));

        observer.action(&ui, "filter", || false, |_| panic!("筛选应等待防抖"));
        let queued = observer.rev.search.load(Ordering::Relaxed);
        observer.stop_for_exit();
        assert!(observer.active(), "关闭仍等待已经启动的工作");
        assert!(Job::search(&view, &observer.rev, queued).is_none());
        let _ = response.apply(&view, &observer.rev, PageKey::Meeting, tomorrow);
        assert_eq!(view.get_rooms().row_count(), 0);
        drop(worker);
        assert!(
            !observer.active(),
            "防抖必须取消，最后一个工作结束后可以退出"
        );
    }
}
