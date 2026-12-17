//! 定时任务页面：独立调度自动启动，页面查询和用户命令分别在后台执行。
#[cfg(windows)]
mod exceed;
use super::{mpsc, AppWindow, Cell, ComponentHandle, Duration, Rc, VecModel};
use jchtools_scheduled_tasks::{
    self as scheduled, IntervalUnit, RunLog, RunRecord, Snapshot, Task,
};
use jchtools_ui::{ScheduledRunRow, ScheduledTaskRow};
use slint::Model;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
};

const SCREEN: i32 = 9;
const REFRESH_INTERVAL: Duration = Duration::from_millis(600);
type Selection = (Option<i64>, Option<i64>);

#[derive(Default)]
struct PageData {
    tasks: Vec<scheduled::TaskStatus>,
    loaded_log: Option<i64>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Request {
    selection: Selection,
    revision: u64,
}

struct Observation {
    _visible: Arc<()>,
    request: Arc<Mutex<Request>>,
    wake: mpsc::SyncSender<()>,
}

type ActiveObservation = Mutex<Option<Observation>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct ScheduledObserver {
    startup: Option<std::thread::JoinHandle<()>>,
    timer: slint::Timer,
    active: Arc<ActiveObservation>,
    revision: Arc<AtomicU64>,
}

impl Drop for ScheduledObserver {
    fn drop(&mut self) {
        *lock(&self.active) = None;
        if let Some(startup) = self.startup.take() {
            // 句柄由窗口生命周期持有；仅退出时等待已经发起的后台交接，不等待任务执行。
            let _ = startup.join();
        }
    }
}

enum Command {
    Save(Task),
    Delete(i64),
    Toggle(i64, bool),
    Run(i64),
    Stop(i64),
    Export(PathBuf, String),
}

enum Message {
    Snapshot(Result<Snapshot, String>),
    History(i64, Result<Vec<RunRecord>, String>),
    Log(i64, Result<RunLog, String>),
}

fn selection(ui: &AppWindow) -> Selection {
    if ui.get_scheduled_log_open() {
        (
            ui.get_scheduled_selected().parse().ok(),
            ui.get_scheduled_selected_run().parse().ok(),
        )
    } else {
        (None, None)
    }
}

fn refresh(ui: &AppWindow, active: &ActiveObservation, revision: &AtomicU64) {
    if ui.get_screen() != SCREEN || ui.get_scheduled_pending() {
        return;
    }
    if let Some(session) = lock(active).as_ref() {
        *lock(&session.request) = Request {
            selection: selection(ui),
            revision: revision.load(Ordering::Relaxed),
        };
        // 只保留一次待处理唤醒；读取时始终采用最新的选择。
        let _ = session.wake.try_send(());
    }
}

fn observe(
    ui: &slint::Weak<AppWindow>,
    data: &Arc<Mutex<PageData>>,
    revision: &Arc<AtomicU64>,
    visible: &Weak<()>,
    request: &Weak<Mutex<Request>>,
    wake: &mpsc::Receiver<()>,
) {
    let mut db = None::<scheduled::Observer>;
    while wake.recv().is_ok() {
        let Some(current) = request.upgrade().map(|latest| *lock(&latest)) else {
            break;
        };
        let is_current =
            || visible.strong_count() != 0 && revision.load(Ordering::Relaxed) == current.revision;
        let post = |message| {
            let (visible, data, revision) = (visible.clone(), data.clone(), revision.clone());
            ui.upgrade_in_event_loop(move |ui| {
                apply_observation(&ui, &data, &visible, &revision, current.revision, message);
            })
            .is_ok()
        };

        if !is_current() {
            continue;
        }
        let db_ref = match &mut db {
            Some(db) => db,
            empty @ None => match scheduled::Observer::open() {
                Ok(opened) => empty.insert(opened),
                Err(error) => {
                    if !post(Message::Snapshot(Err(error))) {
                        break;
                    }
                    continue;
                }
            },
        };
        if !is_current() {
            continue;
        }
        let result = db_ref.list();
        let failed = result.is_err();
        if !post(Message::Snapshot(result)) {
            break;
        }
        if failed {
            // 连接初始化或读库失败后，下轮重新打开，允许恢复。
            db = None;
            continue;
        }
        let selection_is_current = || {
            is_current()
                && request
                    .upgrade()
                    .is_some_and(|latest| *lock(&latest) == current)
        };
        if let Some(id) = current.selection.0 {
            if selection_is_current() && !post(Message::History(id, db_ref.history(id))) {
                break;
            }
        }
        if let Some(id) = current.selection.1 {
            if selection_is_current() && !post(Message::Log(id, db_ref.read_log(id))) {
                break;
            }
        }
    }
}

fn start_service(ui: &AppWindow) -> std::thread::JoinHandle<()> {
    jchtools_foundation::perf_span!("gui_startup_scheduled_tasks_dispatch");
    let weak = ui.as_weak();
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        jchtools_foundation::perf_span!("gui_startup_scheduled_tasks_check");
        let result = scheduled::ensure_started();
        #[cfg(feature = "perf-tracing")]
        tracing::info!(
            target: "perf",
            event = "gui_startup_background_checked",
            component = "scheduled_tasks",
            ok = result.is_ok(),
        );
        if let Err(error) = result {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if !ui.get_scheduled_pending() && ui.get_scheduled_error().is_empty() {
                    ui.set_scheduled_error(error.into());
                }
            });
        }
    })
}

// UTC keeps timestamps unambiguous across platforms.
fn timestamp(milliseconds: i64) -> String {
    chrono::DateTime::from_timestamp_millis(milliseconds).map_or_else(
        || format!("{milliseconds} ms UTC"),
        |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    )
}

fn log_text(log: &RunLog) -> String {
    let record = &log.record;
    format!(
        "命令：{}\n工作目录：{}\n开始时间：{}\n结束时间：{}\n耗时：{}\n触发方式：{}\n状态：{}\n退出码：{}\n{}\n--- 标准输出 stdout ---\n{}\n--- 错误输出 stderr ---\n{}",
        record.command,
        record.working_directory,
        timestamp(record.started_at),
        record.ended_at.map_or_else(|| "尚未结束".into(), timestamp),
        record.duration_ms.map_or_else(|| "尚未结束".into(), |value| format!("{value} 毫秒")),
        record.trigger,
        record.status,
        record.exit_code.map_or_else(|| "不可用".into(), |value| value.to_string()),
        if record.truncated { "输出已截断，仅保留最新尾部。" } else { "" },
        log.stdout,
        log.stderr,
    )
}

fn positive(text: &str, name: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{name}必须是正整数"));
    }
    match text.parse::<u64>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(format!("{name}必须是范围内的正整数")),
    }
}

fn draft(ui: &AppWindow, id: i64) -> Result<Task, String> {
    let mut environment = BTreeMap::new();
    let env = ui.get_scheduled_environment();
    for line in env.lines().filter(|line| !line.trim().is_empty()) {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| "环境变量每行须为 KEY=VALUE".to_string())?;
        let key = key.trim();
        if key.is_empty()
            || key.contains('\0')
            || value.contains('\0')
            || environment.contains_key(key)
        {
            return Err("环境变量名称不能为空、重复或包含空字符".into());
        }
        environment.insert(key.to_string(), value.to_string());
    }
    let timeout = ui.get_scheduled_timeout();
    Ok(Task {
        id,
        name: ui.get_scheduled_name().to_string(),
        command: ui.get_scheduled_command().to_string(),
        working_directory: ui.get_scheduled_directory().to_string(),
        interval: positive(ui.get_scheduled_interval().as_str(), "周期")?,
        unit: if ui.get_scheduled_unit() == 1 {
            IntervalUnit::Hours
        } else {
            IntervalUnit::Minutes
        },
        enabled: ui.get_scheduled_enabled(),
        shell: if ui.get_scheduled_shell() == 1 {
            "powershell.exe"
        } else {
            "cmd.exe"
        }
        .into(),
        environment,
        timeout_seconds: if timeout.trim().is_empty() {
            None
        } else {
            Some(positive(timeout.as_str(), "超时")?)
        },
    })
}

fn set_draft(ui: &AppWindow, task: &Task) {
    ui.set_scheduled_name(task.name.clone().into());
    ui.set_scheduled_command(task.command.clone().into());
    ui.set_scheduled_directory(task.working_directory.clone().into());
    ui.set_scheduled_interval(task.interval.to_string().into());
    ui.set_scheduled_unit(i32::from(task.unit == IntervalUnit::Hours));
    ui.set_scheduled_shell(i32::from(task.shell.eq_ignore_ascii_case("powershell.exe")));
    ui.set_scheduled_environment(
        task.environment
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    );
    ui.set_scheduled_timeout(
        task.timeout_seconds
            .map_or_else(String::new, |value| value.to_string())
            .into(),
    );
    ui.set_scheduled_enabled(task.enabled);
    ui.set_scheduled_advanced(false);
    ui.set_scheduled_error("".into());
    ui.set_scheduled_editor_open(true);
}

fn send_action(ui: &AppWindow, observer: &ScheduledObserver, command: Command) {
    if ui.get_scheduled_pending() {
        return;
    }
    ui.set_scheduled_error("".into());
    ui.set_scheduled_pending(true);
    observer.revision.fetch_add(1, Ordering::Relaxed);
    let (active, revision) = (Arc::downgrade(&observer.active), observer.revision.clone());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let save = matches!(&command, Command::Save(_));
        let result = match command {
            Command::Save(task) => scheduled::save(&task).map(|_| ()),
            Command::Delete(id) => scheduled::delete(id),
            Command::Toggle(id, enabled) => scheduled::set_enabled(id, enabled),
            Command::Run(id) => scheduled::ensure_started().and_then(|()| scheduled::run_now(id)),
            Command::Stop(id) => scheduled::stop_run(id),
            Command::Export(path, text) => {
                let request_id = jchtools_foundation::logging::new_operation_id();
                tracing::info!(component = "scheduled_tasks_gui", event = "log_export_started", operation_id = %request_id, request_id = %request_id, attempt = 1, path = %path.display(), bytes = text.len(), "开始导出任务日志");
                std::fs::write(&path, text).map(|()| {
                    tracing::info!(component = "scheduled_tasks_gui", event = "log_export_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, "任务日志已导出");
                }).map_err(|error| {
                    tracing::error!(component = "scheduled_tasks_gui", event = "log_export_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, error_type = ?error.kind(), error_code = ?error.raw_os_error(), "任务日志导出失败");
                    format!("导出日志失败：{error}")
                })
            }
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_scheduled_pending(false);
            match result {
                Ok(()) => {
                    ui.set_scheduled_error("".into());
                    if save {
                        ui.set_scheduled_editor_open(false);
                    }
                }
                Err(error) => ui.set_scheduled_error(error.into()),
            }
            if let Some(active) = active.upgrade() {
                refresh(&ui, &active, &revision);
            }
        });
    });
}

pub(super) fn wire_scheduled_tasks(ui: &AppWindow) -> Rc<ScheduledObserver> {
    #[cfg(windows)]
    exceed::wire(ui);
    #[cfg(not(windows))]
    {
        let weak = ui.as_weak();
        ui.on_exceed_action(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.set_exceed_status("仅支持 Windows".into());
            }
        });
    }
    let observer = Rc::new(ScheduledObserver {
        startup: Some(start_service(ui)),
        timer: slint::Timer::default(),
        active: Arc::default(),
        revision: Arc::default(),
    });
    ui.set_scheduled_status("正在连接独立后台…".into());
    let data = Arc::new(Mutex::new(PageData::default()));
    let editor_id = Rc::new(Cell::new(0_i64));

    let dispatch = {
        let observer = Rc::downgrade(&observer);
        Rc::new(move |ui: &AppWindow, command| {
            if let Some(observer) = observer.upgrade() {
                send_action(ui, &observer, command);
            }
        })
    };
    let refresh_logs = {
        let observer = Rc::downgrade(&observer);
        Rc::new(move |ui: &AppWindow| {
            if let Some(observer) = observer.upgrade() {
                observer.revision.fetch_add(1, Ordering::Relaxed);
                refresh(ui, &observer.active, &observer.revision);
            }
        })
    };

    {
        let weak = ui.as_weak();
        let editor_id = editor_id.clone();
        ui.on_scheduled_new(move || {
            if let Some(ui) = weak.upgrade() {
                editor_id.set(0);
                set_draft(
                    &ui,
                    &Task {
                        id: 0,
                        name: String::new(),
                        command: String::new(),
                        working_directory: String::new(),
                        interval: 1,
                        unit: IntervalUnit::Minutes,
                        enabled: false,
                        shell: "cmd.exe".into(),
                        environment: BTreeMap::new(),
                        timeout_seconds: None,
                    },
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let data = data.clone();
        let editor_id = editor_id.clone();
        ui.on_scheduled_edit(move |id| {
            if let Some(ui) = weak.upgrade() {
                if let Ok(id) = id.parse::<i64>() {
                    if let Some(task) = lock(&data).tasks.iter().find(|entry| entry.task.id == id) {
                        editor_id.set(id);
                        set_draft(&ui, &task.task);
                    } else {
                        ui.set_scheduled_error("任务不存在，请刷新后重试".into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dispatch = dispatch.clone();
        ui.on_scheduled_save(move || {
            if let Some(ui) = weak.upgrade() {
                match draft(&ui, editor_id.get()) {
                    Ok(task) => dispatch(&ui, Command::Save(task)),
                    Err(error) => ui.set_scheduled_error(error.into()),
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_scheduled_browse(move || {
            if let Some(ui) = weak.upgrade() {
                let entered = ui.get_scheduled_directory();
                super::task_flow::pick_directory(
                    &ui,
                    "选择任务工作目录",
                    entered.as_str(),
                    |ui, path| {
                        ui.set_scheduled_directory(path.to_string_lossy().into_owned().into());
                    },
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dispatch = dispatch.clone();
        let data = data.clone();
        ui.on_scheduled_delete(move |id| {
            if let (Some(ui), Ok(id)) = (weak.upgrade(), id.parse::<i64>()) {
                if lock(&data)
                    .tasks
                    .iter()
                    .any(|entry| entry.task.id == id && entry.running)
                {
                    ui.set_scheduled_error("任务正在运行，请先停止本次执行".into());
                } else {
                    dispatch(&ui, Command::Delete(id));
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dispatch = dispatch.clone();
        let data = data.clone();
        ui.on_scheduled_toggle(move |id| {
            if let (Some(ui), Ok(id)) = (weak.upgrade(), id.parse::<i64>()) {
                if let Some(entry) = lock(&data).tasks.iter().find(|entry| entry.task.id == id) {
                    dispatch(&ui, Command::Toggle(id, !entry.task.enabled));
                } else {
                    ui.set_scheduled_error("任务不存在，请刷新后重试".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dispatch = dispatch.clone();
        ui.on_scheduled_run(move |id| {
            if let (Some(ui), Ok(id)) = (weak.upgrade(), id.parse::<i64>()) {
                dispatch(&ui, Command::Run(id));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dispatch = dispatch.clone();
        ui.on_scheduled_stop(move |id| {
            if let (Some(ui), Ok(id)) = (weak.upgrade(), id.parse::<i64>()) {
                dispatch(&ui, Command::Stop(id));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let data = data.clone();
        let refresh_logs = refresh_logs.clone();
        ui.on_scheduled_show_logs(move |id| {
            if let Some(ui) = weak.upgrade() {
                lock(&data).loaded_log = None;
                ui.set_scheduled_selected(id);
                ui.set_scheduled_selected_run("".into());
                ui.set_scheduled_runs(Rc::new(VecModel::<ScheduledRunRow>::default()).into());
                ui.set_scheduled_log_text("请选择执行记录".into());
                ui.set_scheduled_error("".into());
                ui.set_scheduled_log_open(true);
                refresh_logs(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let data = data.clone();
        ui.on_scheduled_select_run(move |id| {
            if let Some(ui) = weak.upgrade() {
                lock(&data).loaded_log = None;
                ui.set_scheduled_selected_run(id);
                ui.set_scheduled_log_text("正在读取日志…".into());
                refresh_logs(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let data = data.clone();
        ui.on_scheduled_export_log(move || {
            if let Some(ui) = weak.upgrade() {
                let loaded_log = lock(&data).loaded_log;
                if loaded_log.is_none()
                    || ui.get_scheduled_selected_run().parse::<i64>().ok() != loaded_log
                {
                    ui.set_scheduled_error("请先选择并加载执行记录".into());
                    return;
                }
                let mut dialog = rfd::FileDialog::new()
                    .set_title("导出执行日志")
                    .set_file_name("scheduled-task-log.txt")
                    .add_filter("文本文件", &["txt"]);
                let start =
                    super::task_flow::directory_dialog_start(ui.get_scheduled_directory().as_str());
                if let Some(start) = &start {
                    dialog = dialog.set_directory(start);
                }
                if let Some(path) =
                    super::logged_file_dialog("导出执行日志", start.as_deref(), || {
                        dialog.save_file()
                    })
                {
                    dispatch(
                        &ui,
                        Command::Export(path, ui.get_scheduled_log_text().to_string()),
                    );
                }
            }
        });
    }

    let visibility = {
        let observer = Rc::downgrade(&observer);
        let weak = ui.as_weak();
        move |visible: bool| {
            let (Some(ui), Some(observer)) = (weak.upgrade(), observer.upgrade()) else {
                return;
            };
            if visible != (ui.get_screen() == SCREEN) {
                return;
            }
            if !visible {
                observer.timer.stop();
                *lock(&observer.active) = None;
                return;
            }
            let mut active = lock(&observer.active);
            if active.is_some() {
                return;
            }
            let (wake, receiver) = mpsc::sync_channel(1);
            let request = Arc::new(Mutex::new(Request::default()));
            let visible = Arc::new(());
            let (weak_request, worker_visible) =
                (Arc::downgrade(&request), Arc::downgrade(&visible));
            *active = Some(Observation {
                _visible: visible,
                request,
                wake,
            });
            drop(active);
            let (data, revision, worker_ui) =
                (data.clone(), observer.revision.clone(), ui.as_weak());
            std::thread::spawn(move || {
                observe(
                    &worker_ui,
                    &data,
                    &revision,
                    &worker_visible,
                    &weak_request,
                    &receiver,
                );
            });

            refresh(&ui, &observer.active, &observer.revision);
            let (weak, ownership) = (ui.as_weak(), Rc::downgrade(&observer));
            observer
                .timer
                .start(slint::TimerMode::Repeated, REFRESH_INTERVAL, move || {
                    if let (Some(ui), Some(observer)) = (weak.upgrade(), ownership.upgrade()) {
                        refresh(&ui, &observer.active, &observer.revision);
                    }
                });
        }
    };
    visibility(ui.get_screen() == SCREEN);
    ui.on_scheduled_visible_changed(visibility);
    observer
}

fn apply_observation(
    ui: &AppWindow,
    data: &Mutex<PageData>,
    visible: &Weak<()>,
    revision: &AtomicU64,
    observed_revision: u64,
    message: Message,
) {
    if ui.get_screen() != SCREEN
        || visible.strong_count() == 0
        || revision.load(Ordering::Relaxed) != observed_revision
    {
        return;
    }
    match message {
        Message::Snapshot(Ok(snapshot)) => {
            ui.set_scheduled_status(
                if snapshot.running {
                    format!(
                        "独立后台运行中 · PID {}",
                        snapshot
                            .pid
                            .map_or_else(|| "正在启动".into(), |pid| pid.to_string())
                    )
                } else {
                    "独立后台未运行".into()
                }
                .into(),
            );
            let rows = snapshot
                .tasks
                .iter()
                .map(|entry| ScheduledTaskRow {
                    id: entry.task.id.to_string().into(),
                    name: entry.task.name.clone().into(),
                    period: format!(
                        "每 {} {}",
                        entry.task.interval,
                        if entry.task.unit == IntervalUnit::Hours {
                            "小时"
                        } else {
                            "分钟"
                        }
                    )
                    .into(),
                    enabled: entry.task.enabled,
                    running: entry.running,
                    state: entry.current_status.clone().into(),
                    result: entry.last_result.clone().into(),
                    next_run: entry.next_run.map_or_else(|| "—".into(), timestamp).into(),
                })
                .collect::<Vec<_>>();
            if !ui.get_scheduled_rows().iter().eq(rows.iter().cloned()) {
                ui.set_scheduled_rows(Rc::new(VecModel::from(rows)).into());
            }
            lock(data).tasks = snapshot.tasks;
        }
        Message::Snapshot(Err(error)) => {
            ui.set_scheduled_status("后台状态未知".into());
            ui.set_scheduled_error(error.into());
        }
        Message::History(id, result) if selection(ui).0 == Some(id) => match result {
            Ok(records) => {
                let rows = records
                    .iter()
                    .map(|record| ScheduledRunRow {
                        id: record.id.to_string().into(),
                        summary: format!(
                            "{} · {} · {}",
                            timestamp(record.started_at),
                            record.trigger,
                            record.status
                        )
                        .into(),
                    })
                    .collect::<Vec<_>>();
                if !ui.get_scheduled_runs().iter().eq(rows.iter().cloned()) {
                    ui.set_scheduled_runs(Rc::new(VecModel::from(rows)).into());
                }
            }
            Err(error) => ui.set_scheduled_error(error.into()),
        },
        Message::Log(id, result) if selection(ui).1 == Some(id) => match result {
            Ok(log) => {
                lock(data).loaded_log = Some(id);
                ui.set_scheduled_log_text(log_text(&log).into());
            }
            Err(error) => {
                lock(data).loaded_log = None;
                ui.set_scheduled_log_text("日志读取失败".into());
                ui.set_scheduled_error(error.into());
            }
        },
        Message::History(_, _) | Message::Log(_, _) => {}
    }
}

#[cfg(test)]
#[test]
fn scheduled_reentry_rejects_old_snapshots_and_preserves_draft_and_selection() {
    super::gui_tests::with_gui(|app| {
        let ui = &app.ui;
        let data = Mutex::new(PageData::default());
        let revision = AtomicU64::new(1);
        let old_owner = Arc::new(());
        let old = Arc::downgrade(&old_owner);
        let snapshot = |pid| {
            Message::Snapshot(Ok(Snapshot {
                running: true,
                pid: Some(pid),
                tasks: Vec::new(),
            }))
        };

        ui.set_screen(SCREEN);
        ui.set_scheduled_editor_open(true);
        ui.set_scheduled_command("echo draft".into());
        ui.set_scheduled_selected("2".into());
        ui.set_scheduled_selected_run("3".into());
        apply_observation(ui, &data, &old, &revision, 1, snapshot(42));
        assert!(ui.get_scheduled_status().as_str().ends_with("42"));

        ui.set_screen(0);
        apply_observation(ui, &data, &old, &revision, 1, snapshot(43));
        assert!(
            ui.get_scheduled_status().as_str().ends_with("42"),
            "隐藏页不得应用列表结果"
        );
        drop(old_owner);

        ui.set_screen(SCREEN);
        apply_observation(ui, &data, &old, &revision, 1, snapshot(44));
        assert!(
            ui.get_scheduled_status().as_str().ends_with("42"),
            "切回后同样不得接收上一轮结果"
        );
        let current = Arc::new(());
        apply_observation(
            ui,
            &data,
            &Arc::downgrade(&current),
            &revision,
            1,
            snapshot(45),
        );
        assert!(ui.get_scheduled_status().as_str().ends_with("45"));
        assert!(ui.get_scheduled_editor_open());
        assert_eq!(ui.get_scheduled_command().as_str(), "echo draft");
        assert_eq!(ui.get_scheduled_selected().as_str(), "2");
        assert_eq!(ui.get_scheduled_selected_run().as_str(), "3");
    })
    .unwrap_or_else(|error| panic!("{error}"));
}
