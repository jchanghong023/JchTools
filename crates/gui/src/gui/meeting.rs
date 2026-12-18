//! 会议预约界面。网络、凭据和状态读写都由工作线程执行。
use chrono::{Datelike, NaiveDate};
use jchtools_meeting_booking::{self as mb, Form, Phase, Task};
use jchtools_ui::{AppWindow, Meeting, MeetingRoom};
use slint::{ComponentHandle, Model, Timer, TimerMode, VecModel};
use std::{
    collections::BTreeSet,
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
        self.rev.search.fetch_add(1, Ordering::Relaxed);
        self.rev.login.fetch_add(1, Ordering::Relaxed);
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
fn rows(v: &Meeting<'_>, items: Vec<MeetingRoom>) {
    v.set_all_chosen(!items.is_empty() && items.iter().all(|r| r.chosen));
    v.set_selected(i32::try_from(items.iter().filter(|r| r.chosen).count()).unwrap_or_default());
    v.set_rooms(Rc::new(VecModel::from(items)).into());
}
fn choices(v: &Meeting<'_>) -> BTreeSet<String> {
    v.get_rooms()
        .iter()
        .filter(|r| r.chosen)
        .map(|r| r.key.to_string())
        .collect()
}
fn form(v: &Meeting<'_>) -> mb::Result<Form> {
    Ok(Form {
        keyword: v.get_location().trim().to_owned(),
        capacity: v
            .get_people()
            .trim()
            .parse()
            .map_err(|_| "最少人数须为正整数")?,
        date: v.get_date().to_string(),
        from: v.get_start_time().to_string(),
        to: v.get_end_time().to_string(),
        topic: v.get_topic().to_string(),
        interval: v
            .get_interval()
            .trim()
            .parse()
            .map_err(|_| "轮询间隔须为正整数")?,
        minutes: v.get_unit() == 1,
        immediate: v.get_immediate(),
        selection: v.get_specific().then(|| choices(v)),
    })
}
fn reset(v: &Meeting<'_>) {
    v.set_fresh(true);
    v.set_success(false);
    v.set_immediate(false);
    v.set_specific(false);
    v.set_topic("".into());
    date(v, mb::tomorrow());
    rows(v, Vec::new());
    v.set_status("尚未启动".into());
    v.set_error("".into());
}

fn present(v: &Meeting<'_>, t: &Task, rev: &Revisions) {
    let changed = !v.get_loaded() || v.get_task_id().as_str() != t.id;
    let ended = v.get_active() && !t.phase.active();
    if changed {
        rev.search.fetch_add(1, Ordering::Relaxed);
        v.set_querying(false);
        v.set_task_id(t.id.as_str().into());
        v.set_fresh(false);
        if t.id.is_empty() {
            reset(v);
        } else {
            let f = &t.form;
            v.set_location(f.keyword.as_str().into());
            v.set_people(f.capacity.to_string().into());
            if let Ok(d) = NaiveDate::parse_from_str(&f.date, "%Y-%m-%d") {
                date(v, d);
            }
            v.set_start_time(f.from.as_str().into());
            v.set_end_time(f.to.as_str().into());
            v.set_topic(f.topic.as_str().into());
            v.set_interval(f.interval.to_string().into());
            v.set_immediate(f.immediate);
            v.set_unit(i32::from(f.minutes));
            v.set_specific(f.selection.is_some());
            rows(v, Vec::new());
        }
    }
    v.set_active(t.phase.active());
    v.set_stopping(t.phase == Phase::Stopping);
    if !v.get_fresh() {
        v.set_success(matches!(t.phase, Phase::Success | Phase::Confirmed));
        v.set_status(t.summary().into());
    }
    if (changed || ended) && !t.phase.active() && v.get_specific() && !v.get_success() {
        v.set_error("重新启动前，请查询并重新勾选指定会议室".into());
    }
    let logs = t
        .logs
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    if v.get_logs().as_str() != logs {
        v.set_logs(logs.into());
    }
}

#[test]
fn mb05_new_and_restored_booking() -> Result<(), String> {
    super::gui_tests::with_gui(|app| {
        let v = app.ui.global::<Meeting<'_>>();
        let rev = Revisions::default();
        let mut task = Task::default();
        present(&v, &task, &rev);
        assert!(!v.get_immediate());
        task.id = "saved".into();
        task.form.immediate = true;
        task.phase = Phase::Running;
        task.rounds = 1;
        task.message = "已查房，计划提交 01/01 15:00:00.100".into();
        present(&v, &task, &rev);
        assert!(v.get_immediate());
        assert!(v.get_status().contains("15:00:00.100 · 已尝试 1 轮"));
        task.phase = Phase::Stopped;
        task.message = "已停止".into();
        present(&v, &task, &rev);
        assert!(!v.get_status().contains("15:00"));
        reset(&v);
        assert!(!v.get_immediate());
    })
}

type Snapshot = (String, String, Task);
fn read() -> mb::Result<Snapshot> {
    let (account, epoch) = mb::account()?;
    Ok((account, epoch, mb::snapshot()?))
}
fn apply(ui: &AppWindow, rev: &Revisions, result: mb::Result<Snapshot>) {
    let v = ui.global::<Meeting<'_>>();
    match result {
        Ok((account, epoch, task)) => {
            if !v.get_loaded() || v.get_epoch().as_str() != epoch {
                rev.search.fetch_add(1, Ordering::Relaxed);
                rev.login.fetch_add(1, Ordering::Relaxed);
                v.set_testing(false);
                v.set_querying(false);
                rows(&v, Vec::new());
                v.set_epoch(epoch.into());
                v.set_saved(account.as_str().into());
                v.set_account(account.into());
                v.set_password("".into());
                v.set_feedback("".into());
            }
            present(&v, &task, rev);
            v.set_loaded(true);
        }
        Err(e) => {
            v.set_error(e.clone().into());
            v.set_feedback(e.into());
        }
    }
}
fn refresh(ui: &AppWindow, rev: &Arc<Revisions>) {
    let v = ui.global::<Meeting<'_>>();
    if v.get_pending() || v.get_saving() || rev.reading.swap(true, Ordering::Relaxed) {
        return;
    }
    let weak = ui.as_weak();
    let rev = Arc::clone(rev);
    let version = rev.status.load(Ordering::Relaxed);
    std::thread::spawn(move || {
        let result = read();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            rev.reading.store(false, Ordering::Relaxed);
            if rev.status.load(Ordering::Relaxed) == version {
                apply(&ui, &rev, result);
            } else if matches!(ui.get_screen(), 7 | 11) {
                refresh(&ui, &rev);
            }
        });
    });
}

fn search(ui: &AppWindow, rev: &Arc<Revisions>, version: u64) {
    let v = ui.global::<Meeting<'_>>();
    let key = v.get_location().trim().to_owned();
    let capacity = v.get_people().trim().parse().unwrap_or_default();
    let selected = choices(&v);
    let epoch = v.get_epoch().to_string();
    let weak = ui.as_weak();
    let worker = Foreground::new(rev);
    let rev = Arc::clone(rev);
    std::thread::spawn(move || {
        let _worker = worker;
        let result = mb::query(&key, capacity, &epoch, &|| {
            rev.search.load(Ordering::Relaxed) != version
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if rev.search.load(Ordering::Relaxed) != version || ui.get_screen() != 11 {
                return;
            }
            let v = ui.global::<Meeting<'_>>();
            v.set_querying(false);
            match result {
                Err(e) => {
                    rows(&v, Vec::new());
                    v.set_error(e.into());
                }
                Ok(list) => {
                    v.set_error(
                        if list.is_empty() {
                            "没有匹配的会议室"
                        } else {
                            ""
                        }
                        .into(),
                    );
                    rows(
                        &v,
                        list.into_iter()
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
                            .collect(),
                    );
                }
            }
        });
    });
}

fn credentials(ui: &AppWindow, rev: &Arc<Revisions>, action: &str) {
    let v = ui.global::<Meeting<'_>>();
    let serial = rev.login.fetch_add(1, Ordering::Relaxed) + 1;
    v.set_feedback("".into());
    v.set_testing(false);
    if action == "credentials" {
        return;
    }
    let test = action == "test";
    let clear = action == "clear";
    v.set_testing(test);
    v.set_saving(!test);
    rev.status.fetch_add(1, Ordering::Relaxed);
    let user = v.get_account().to_string();
    let password = v.get_password().to_string();
    let weak = ui.as_weak();
    let worker = Foreground::new(rev);
    let rev = Arc::clone(rev);
    std::thread::spawn(move || {
        let _worker = worker;
        if test {
            let result = mb::test_login(&user, &password, &|| {
                rev.login.load(Ordering::Relaxed) != serial
            });
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if rev.login.load(Ordering::Relaxed) == serial {
                    let v = ui.global::<Meeting<'_>>();
                    v.set_testing(false);
                    v.set_feedback(
                        result.map_or_else(std::convert::Into::into, |()| "验证成功".into()),
                    );
                }
            });
        } else {
            let result = mb::configure((!clear).then_some((user.as_str(), password.as_str())))
                .and_then(|()| read());
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let v = ui.global::<Meeting<'_>>();
                v.set_saving(false);
                let ok = result.is_ok();
                apply(&ui, &rev, result);
                if ok {
                    v.set_feedback(if clear { "已清除" } else { "已保存" }.into());
                }
            });
        }
    });
}

fn command(ui: &AppWindow, rev: &Arc<Revisions>, action: &str) {
    let v = ui.global::<Meeting<'_>>();
    if v.get_pending() || v.get_saving() {
        return;
    }
    let draft = if action == "start" {
        match form(&v) {
            Ok(f) => Some(f),
            Err(e) => {
                v.set_error(e.into());
                return;
            }
        }
    } else {
        None
    };
    v.set_error("".into());
    v.set_pending(true);
    rev.status.fetch_add(1, Ordering::Relaxed);
    let id = v.get_task_id().to_string();
    let epoch = v.get_epoch().to_string();
    let action = action.to_owned();
    let weak = ui.as_weak();
    let rev = Arc::clone(rev);
    std::thread::spawn(move || {
        let outcome = match (action.as_str(), draft) {
            ("start", Some(f)) => mb::start(f, &epoch),
            ("stop", _) => mb::stop(&id),
            ("erase", _) => mb::clear_logs(&id),
            _ => return,
        };
        let snapshot = read();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let v = ui.global::<Meeting<'_>>();
            v.set_pending(false);
            apply(&ui, &rev, snapshot);
            if let Err(e) = outcome {
                v.set_error(e.into());
            }
        });
    });
}

impl Observer {
    #[cfg(windows)]
    pub(super) fn active(&self) -> bool {
        self.debounce.running() || self.rev.workers.load(Ordering::Acquire) != 0
    }

    #[cfg(windows)]
    pub(super) fn stop_for_exit(&self) {
        self.poll.stop();
        self.debounce.stop();
        self.rev.search.fetch_add(1, Ordering::Relaxed);
        self.rev.login.fetch_add(1, Ordering::Relaxed);
    }

    fn page(&self, ui: &AppWindow) {
        self.poll.stop();
        self.debounce.stop();
        self.rev.search.fetch_add(1, Ordering::Relaxed);
        self.rev.login.fetch_add(1, Ordering::Relaxed);
        self.rev.status.fetch_add(1, Ordering::Relaxed);
        let v = ui.global::<Meeting<'_>>();
        v.set_testing(false);
        v.set_querying(false);
        if ui.get_screen() != 7 {
            v.set_password("".into());
            v.set_feedback("".into());
            v.set_account(v.get_saved());
        }
        if matches!(ui.get_screen(), 7 | 11) {
            refresh(ui, &self.rev);
            if ui.get_screen() == 11 {
                let weak = ui.as_weak();
                let rev = Arc::clone(&self.rev);
                self.poll
                    .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                        if let Some(ui) = weak.upgrade() {
                            refresh(&ui, &rev);
                        }
                    });
            }
        }
    }
    fn action(&self, ui: &AppWindow, action: &str) {
        let v = ui.global::<Meeting<'_>>();
        if action == "page" {
            self.page(ui);
            return;
        }
        if super::exit_paused() || ui.get_confirm_kind() != 0 {
            return;
        }
        if ui.get_screen() == 7 {
            credentials(ui, &self.rev, action);
            return;
        }
        if ui.get_screen() != 11 {
            return;
        }
        match action {
            "filter" | "query" => {
                self.debounce.stop();
                let version = self.rev.search.fetch_add(1, Ordering::Relaxed) + 1;
                if action == "filter" {
                    rows(&v, Vec::new());
                }
                v.set_error("".into());
                v.set_querying(v.get_specific());
                if !v.get_specific() {
                    return;
                }
                let weak = ui.as_weak();
                let rev = Arc::clone(&self.rev);
                self.debounce.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(300),
                    move || {
                        if rev.search.load(Ordering::Relaxed) == version {
                            if let Some(ui) = weak.upgrade() {
                                search(&ui, &rev, version);
                            }
                        }
                    },
                );
            }
            "new" => {
                self.rev.search.fetch_add(1, Ordering::Relaxed);
                self.debounce.stop();
                v.set_querying(false);
                reset(&v);
            }
            "start" | "erase" | "stop" => command(ui, &self.rev, action),
            _ => {}
        }
    }
}

pub(super) fn wire(ui: &AppWindow) -> Rc<Observer> {
    let v = ui.global::<Meeting<'_>>();
    let observer = Rc::new(Observer::default());
    let weak = ui.as_weak();
    let active = Rc::downgrade(&observer);
    v.on_action(move |a| {
        if let (Some(ui), Some(observer)) = (weak.upgrade(), active.upgrade()) {
            observer.action(&ui, a.as_str());
        }
    });
    let weak = ui.as_weak();
    v.on_set_date(move |year, month, day| {
        if let (Some(ui), Ok(m), Ok(d)) = (weak.upgrade(), u32::try_from(month), u32::try_from(day))
        {
            if let Some(value) = NaiveDate::from_ymd_opt(year, m, d) {
                date(&ui.global(), value);
            }
        }
    });
    v.on_part(|s, i| {
        s.split(':')
            .nth(usize::from(i != 0))
            .and_then(|n| n.parse::<i32>().ok())
            .unwrap_or_default()
            .clamp(0, if i == 0 { 23 } else { 59 })
    });
    let weak = ui.as_weak();
    v.on_choose(move |index, on| {
        if let Some(ui) = weak.upgrade() {
            let v = ui.global::<Meeting<'_>>();
            let mut items: Vec<_> = v.get_rooms().iter().collect();
            for (i, r) in items.iter_mut().enumerate() {
                if index < 0 || usize::try_from(index) == Ok(i) {
                    r.chosen = on;
                }
            }
            rows(&v, items);
        }
    });
    observer
}
