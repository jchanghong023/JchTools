//! 定时任务页面：独立调度自动启动，页面查询和用户命令分别在后台执行。
#[cfg(windows)]
mod exceed;
use super::{mpsc, AppWindow, Cell, ComponentHandle, Duration, Rc, VecModel};
use super::task_flow::DirectoryChoice;
use jchtools_scheduled_tasks::{
    self as scheduled, IntervalUnit, RunLog, RunRecord, Snapshot, Task,
};
#[cfg(test)]
use jchtools_ui::PageKey;
use jchtools_ui::{ScheduledRunRow, ScheduledTaskRow};
use slint::{Model, SharedString};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
};

const REFRESH_INTERVAL: Duration = Duration::from_millis(600);
type Selection = (Option<i64>, Option<i64>);

#[derive(Default)]
struct PageData {
    tasks: Vec<scheduled::TaskStatus>,
    loaded_log: Option<i64>,
    errors: ObservationErrors,
}

#[derive(Default)]
struct ObservationErrors {
    status: Option<String>,
    history: Option<String>,
    log: Option<String>,
}

impl ObservationErrors {
    fn message(&self) -> Option<&str> {
        self.log
            .as_deref()
            .or(self.history.as_deref())
            .or(self.status.as_deref())
    }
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

enum VisibilityChange {
    Ignore,
    Leave,
    Enter(ObservationWorker),
}

fn change_visibility(active: &ActiveObservation, expected: bool, visible: bool) -> VisibilityChange {
    if visible != expected {
        return VisibilityChange::Ignore;
    }
    if visible {
        start_observation(active).map_or(VisibilityChange::Ignore, VisibilityChange::Enter)
    } else {
        *lock(active) = None;
        VisibilityChange::Leave
    }
}

struct ObservationWorker {
    visible: Weak<()>,
    request: Weak<Mutex<Request>>,
    wake: mpsc::Receiver<()>,
}

fn start_observation(active: &ActiveObservation) -> Option<ObservationWorker> {
    let mut active = lock(active);
    if active.is_some() {
        return None;
    }
    let (wake, receiver) = mpsc::sync_channel(1);
    let request = Arc::new(Mutex::new(Request::default()));
    let visible = Arc::new(());
    let worker = ObservationWorker {
        visible: Arc::downgrade(&visible),
        request: Arc::downgrade(&request),
        wake: receiver,
    };
    *active = Some(Observation {
        _visible: visible,
        request,
        wake,
    });
    Some(worker)
}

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
    Save(Task, bool),
    Delete(i64),
    Toggle(i64, bool),
    Run(i64),
    Stop(i64, i64),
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

fn observing(ui: &AppWindow) -> bool {
    ui.get_observing_scheduled()
}

fn refresh(ui: &AppWindow, active: &ActiveObservation, revision: &AtomicU64) {
    if !observing(ui) || ui.get_scheduled_pending() {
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

trait TaskSource {
    fn list(&self) -> Result<Snapshot, String>;
    fn history(&self, id: i64) -> Result<Vec<RunRecord>, String>;
    fn read_log(&self, id: i64) -> Result<RunLog, String>;
}

impl TaskSource for scheduled::Observer {
    fn list(&self) -> Result<Snapshot, String> {
        scheduled::Observer::list(self)
    }

    fn history(&self, id: i64) -> Result<Vec<RunRecord>, String> {
        scheduled::Observer::history(self, id)
    }

    fn read_log(&self, id: i64) -> Result<RunLog, String> {
        scheduled::Observer::read_log(self, id)
    }
}

fn observe<Db: TaskSource>(
    revision: &AtomicU64,
    visible: &Weak<()>,
    request: &Weak<Mutex<Request>>,
    mut wait: impl FnMut() -> bool,
    mut open: impl FnMut() -> Result<Db, String>,
    mut post: impl FnMut(u64, Message) -> bool,
) {
    let mut db = None;
    let mut completed = None;
    while wait() {
        let Some(current) = request.upgrade().map(|latest| *lock(&latest)) else {
            break;
        };
        let is_current =
            || visible.strong_count() != 0 && revision.load(Ordering::Relaxed) == current.revision;
        let mut post = |message| post(current.revision, message);

        if !is_current() {
            continue;
        }
        let db_ref = match &mut db {
            Some(db) => db,
            empty @ None => match open() {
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
        if completed != Some(current) {
            completed = None;
        }
        if let Some(id) = current.selection.0.filter(|_| selection_is_current()) {
            let history = db_ref.history(id);
            let evicted = completed.is_some() && history.as_ref().is_ok_and(|records| {
                !records.iter().any(|record| Some(record.id) == current.selection.1)
            });
            if !post(Message::History(id, history)) {
                break;
            }
            if evicted {
                completed = None;
                continue;
            }
        }
        if let Some(id) = current.selection.1.filter(|_| completed.is_none() && selection_is_current()) {
            let log = db_ref.read_log(id);
            // 只缓存已成功读取的终态；运行中和读取失败均由下一轮继续刷新。
            if log.as_ref().is_ok_and(|log| log.record.status != "运行中") {
                completed = Some(current);
            }
            if !post(Message::Log(id, log)) {
                break;
            }
        }
    }
}

#[cfg(not(windows))]
fn start_service(ui: &AppWindow, data: Arc<Mutex<PageData>>) -> std::thread::JoinHandle<()> {
    jchtools_foundation::perf_span!("gui_startup_scheduled_tasks_dispatch");
    let weak = ui.as_weak();
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        check_startup(scheduled::ensure_started, |error| {
            let _ = weak.upgrade_in_event_loop(move |ui| report_start_failure(&ui, &data, error));
        });
    })
}

#[cfg(any(test, not(windows)))]
fn check_startup(ensure: impl FnOnce() -> Result<(), String>, report_error: impl FnOnce(String)) {
    jchtools_foundation::perf_span!("gui_startup_scheduled_tasks_check");
    let result = ensure();
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "gui_startup_background_checked",
        component = "scheduled_tasks",
        ok = result.is_ok(),
    );
    if let Err(error) = result {
        report_error(error);
    }
}

// 统一使用 UTC，避免各地时间格式歧义。
pub(super) fn timestamp(milliseconds: i64) -> String {
    chrono::DateTime::from_timestamp_millis(milliseconds).map_or_else(
        || format!("{milliseconds} ms UTC"),
        |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    )
}

pub(super) fn log_text(log: &RunLog) -> String {
    let record = &log.record;
    let missing_time = if record.status == "运行中" { "尚未结束" } else { "未知" };
    let failure = record.launch_failure.as_ref().map_or_else(String::new, |reason| format!("启动失败：{reason}\n"));
    format!(
        "命令：{}\n工作目录：{}\n开始时间：{}\n结束时间：{}\n耗时：{}\n触发方式：{}\n状态：{}\n退出码：{}\n{}{}\n--- 标准输出 stdout ---\n{}\n--- 错误输出 stderr ---\n{}",
        record.command,
        record.working_directory,
        timestamp(record.started_at),
        record.ended_at.map_or_else(|| missing_time.into(), timestamp),
        record.duration_ms.map_or_else(|| missing_time.into(), |value| format!("{value} 毫秒")),
        record.trigger,
        record.status,
        record.exit_code.map_or_else(|| "不可用".into(), |value| value.to_string()),
        failure,
        if record.truncated { "输出已截断，仅保留最新尾部。" } else { "" },
        log.stdout,
        log.stderr,
    )
}

pub(super) fn positive(text: &str, name: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{name}必须是正整数"));
    }
    match text.parse::<u64>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(format!("{name}必须是范围内的正整数")),
    }
}

fn parse_environment(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut environment = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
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
    scheduled::validate_environment_names(&environment)?;
    Ok(environment)
}

struct Draft<'a> {
    name: &'a str,
    command: &'a str,
    directory: &'a str,
    interval: &'a str,
    unit: i32,
    enabled: bool,
    shell: i32,
    environment: &'a str,
    timeout: &'a str,
}

impl Draft<'_> {
    fn task(self, id: i64) -> Result<Task, String> {
        let environment = parse_environment(self.environment)?;
        let interval = positive(self.interval, "周期")?;
        let timeout_seconds = if self.timeout.trim().is_empty() {
            None
        } else {
            Some(positive(self.timeout, "超时")?)
        };
        Ok(Task {
            id,
            name: self.name.into(),
            command: self.command.into(),
            working_directory: self.directory.into(),
            interval,
            unit: if self.unit == 1 {
                IntervalUnit::Hours
            } else {
                IntervalUnit::Minutes
            },
            enabled: self.enabled,
            shell: if self.shell == 1 {
                "powershell.exe"
            } else {
                "cmd.exe"
            }
            .into(),
            environment,
            timeout_seconds,
        })
    }
}

fn draft(ui: &AppWindow, id: i64) -> Result<Task, String> {
    Draft {
        name: ui.get_scheduled_name().as_str(),
        command: ui.get_scheduled_command().as_str(),
        directory: ui.get_scheduled_directory().as_str(),
        interval: ui.get_scheduled_interval().as_str(),
        unit: ui.get_scheduled_unit(),
        enabled: ui.get_scheduled_enabled(),
        shell: ui.get_scheduled_shell(),
        environment: ui.get_scheduled_environment().as_str(),
        timeout: ui.get_scheduled_timeout().as_str(),
    }
    .task(id)
}

fn environment_text(environment: &BTreeMap<String, String>) -> String {
    environment
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn set_draft(ui: &AppWindow, task: &Task) {
    ui.set_scheduled_name(task.name.clone().into());
    ui.set_scheduled_command(task.command.clone().into());
    ui.set_scheduled_directory(task.working_directory.clone().into());
    ui.set_scheduled_interval(task.interval.to_string().into());
    ui.set_scheduled_unit(i32::from(task.unit == IntervalUnit::Hours));
    ui.set_scheduled_shell(i32::from(task.shell.eq_ignore_ascii_case("powershell.exe")));
    ui.set_scheduled_environment(environment_text(&task.environment).into());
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

fn new_draft(ui: &AppWindow, data: &Mutex<PageData>, editor: &Cell<(i64, bool)>) {
    lock(data).errors = ObservationErrors::default();
    editor.set((0, false));
    set_draft(
        ui,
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

fn edit_draft(ui: &AppWindow, data: &Mutex<PageData>, editor: &Cell<(i64, bool)>, id: &str) {
    let Ok(id) = id.parse::<i64>() else { return };
    let mut data = lock(data);
    data.errors = ObservationErrors::default();
    match data.task(id) {
        Ok(task) if task.current_status == "配置损坏" => {
            ui.set_scheduled_error(DAMAGED_TASK.into());
        }
        Ok(task) => {
            editor.set((id, task.task.enabled));
            set_draft(ui, &task.task);
        }
        Err(error) => ui.set_scheduled_error(error.into()),
    }
}

fn prepare_save(ui: &AppWindow, data: &Mutex<PageData>, editor: &Cell<(i64, bool)>) -> Option<Command> {
    let (id, original_enabled) = editor.get();
    match draft(ui, id) {
        Ok(task) => {
            let update_enabled = task.enabled != original_enabled;
            Some(Command::Save(task, update_enabled))
        }
        Err(error) => {
            action_error(ui, data, error);
            None
        }
    }
}

fn show_logs(ui: &AppWindow, data: &Mutex<PageData>, id: SharedString) {
    {
        let mut data = lock(data);
        data.loaded_log = None;
        data.errors = ObservationErrors::default();
        let title = id.parse().ok().and_then(|task_id| data.task(task_id).ok())
            .map_or_else(SharedString::default, |task| task.task.name.as_str().into());
        ui.set_scheduled_log_title(title);
    }
    ui.set_scheduled_selected(id);
    ui.set_scheduled_selected_run("".into());
    ui.set_scheduled_runs(Rc::new(VecModel::<ScheduledRunRow>::default()).into());
    ui.set_scheduled_log_text("请选择执行记录".into());
    ui.set_scheduled_error("".into());
    ui.set_scheduled_log_open(true);
}

fn select_run(ui: &AppWindow, data: &Mutex<PageData>, id: SharedString) {
    observation_error(ui, data, |errors| errors.log = None);
    lock(data).loaded_log = None;
    ui.set_scheduled_selected_run(id);
    ui.set_scheduled_log_text("正在读取日志…".into());
}

fn prepare_export(
    ui: &AppWindow,
    data: &Mutex<PageData>,
    choose_path: impl FnOnce(&str) -> Option<PathBuf>,
) -> Option<Command> {
    if !lock(data).can_export(ui.get_scheduled_selected_run().as_str()) {
        action_error(ui, data, "请先选择并加载执行记录".into());
        return None;
    }
    // 对话框可能处理已排队的刷新；导出点击时已显示的日志，而不是弹窗期间的提示或新内容。
    let text = ui.get_scheduled_log_text();
    let path = choose_path(ui.get_scheduled_directory().as_str())?;
    Some(Command::Export(path, text.to_string()))
}

fn choose_log_path(
    directory: &str,
    initial_directory: impl FnOnce(&str) -> Option<PathBuf>,
    save_file: impl FnOnce(Option<&std::path::Path>) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let start = initial_directory(directory);
    super::logged_file_dialog("导出执行日志", start.as_deref(), || {
        save_file(start.as_deref())
    })
}

fn log_dialog(start: Option<&std::path::Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("导出执行日志")
        .set_file_name("scheduled-task-log.txt")
        .add_filter("文本文件", &["txt"]);
    if let Some(start) = start {
        dialog = dialog.set_directory(start);
    }
    dialog.save_file()
}

fn action_error(ui: &AppWindow, data: &Mutex<PageData>, error: String) {
    lock(data).errors = ObservationErrors::default();
    ui.set_scheduled_error(error.into());
}

fn observation_error(
    ui: &AppWindow,
    data: &Mutex<PageData>,
    update: impl FnOnce(&mut ObservationErrors),
) {
    let mut data = lock(data);
    let current = ui.get_scheduled_error();
    if !current.is_empty() && data.errors.message().is_none() {
        return;
    }
    update(&mut data.errors);
    let message = data.errors.message().unwrap_or_default();
    if current.as_str() != message {
        let text = SharedString::from(message);
        drop(data);
        ui.set_scheduled_error(text);
    }
}

fn status_error(ui: &AppWindow, data: &Mutex<PageData>, error: Option<String>) {
    observation_error(ui, data, |errors| errors.status = error);
}

#[cfg(any(test, not(windows)))]
fn report_start_failure(ui: &AppWindow, data: &Mutex<PageData>, error: String) {
    if !ui.get_scheduled_pending() && ui.get_scheduled_error().is_empty() {
        status_error(ui, data, Some(error));
    }
}

fn begin_action(ui: &AppWindow, data: &Mutex<PageData>, revision: &AtomicU64) -> bool {
    if ui.get_scheduled_pending() {
        return false;
    }
    action_error(ui, data, String::new());
    ui.set_scheduled_pending(true);
    revision.fetch_add(1, Ordering::Relaxed);
    true
}

fn finish_action(ui: &AppWindow, data: &Mutex<PageData>, result: Result<(), String>, save: bool) {
    ui.set_scheduled_pending(false);
    match result {
        Ok(()) => {
            action_error(ui, data, String::new());
            if save {
                ui.set_scheduled_editor_open(false);
            }
        }
        Err(error) => action_error(ui, data, error),
    }
}

trait CommandIo {
    fn save(&self, task: &Task, update_enabled: bool) -> Result<(), String>;
    fn delete(&self, id: i64) -> Result<(), String>;
    fn toggle(&self, id: i64, enabled: bool) -> Result<(), String>;
    fn ensure_started(&self) -> Result<(), String>;
    fn run(&self, id: i64) -> Result<(), String>;
    fn stop(&self, id: i64, run_id: i64) -> Result<(), String>;
    fn write_log(&self, path: &std::path::Path, text: &str) -> std::io::Result<()>;
}

struct Scheduler;

impl CommandIo for Scheduler {
    fn save(&self, task: &Task, update_enabled: bool) -> Result<(), String> {
        scheduled::save_edit(task, update_enabled).map(|_| ())
    }
    fn delete(&self, id: i64) -> Result<(), String> {
        scheduled::delete(id)
    }
    fn toggle(&self, id: i64, enabled: bool) -> Result<(), String> {
        scheduled::set_enabled(id, enabled)
    }
    fn ensure_started(&self) -> Result<(), String> {
        #[cfg(windows)]
        super::background::activate_foreground()?;
        scheduled::ensure_started()
    }
    fn run(&self, id: i64) -> Result<(), String> {
        scheduled::run_now(id)
    }
    fn stop(&self, id: i64, run_id: i64) -> Result<(), String> {
        scheduled::stop_run(id, run_id)
    }

    fn write_log(&self, path: &std::path::Path, text: &str) -> std::io::Result<()> {
        std::fs::write(path, text)
    }
}

impl Command {
    fn execute(self, actions: &impl CommandIo) -> (Result<(), String>, bool) {
        let save = matches!(&self, Self::Save(..));
        let result = match self {
            Self::Save(task, update_enabled) => actions.save(&task, update_enabled),
            Self::Delete(id) => actions.delete(id),
            Self::Toggle(id, enabled) => actions.toggle(id, enabled),
            Self::Run(id) => actions.ensure_started().and_then(|()| actions.run(id)),
            Self::Stop(id, run) => actions.stop(id, run),
            Self::Export(path, text) => {
                export_log(&path, &text, |path, text| actions.write_log(path, text))
            }
        };
        (result, save)
    }
}

fn dispatch_result(
    ui: &AppWindow,
    data: &Mutex<PageData>,
    result: Result<(), String>,
    save: bool,
    active: &Weak<ActiveObservation>,
    revision: &AtomicU64,
) {
    finish_action(ui, data, result, save);
    if let Some(active) = active.upgrade() {
        refresh(ui, &active, revision);
    }
}

struct CommandJob {
    command: Command,
    data: Arc<Mutex<PageData>>,
    active: Weak<ActiveObservation>,
    revision: Arc<AtomicU64>,
}

impl CommandJob {
    fn run(self, actions: &impl CommandIo) -> impl FnOnce(&AppWindow) + Send + 'static {
        let Self {
            command,
            data,
            active,
            revision,
        } = self;
        let (result, save) = command.execute(actions);
        move |ui| dispatch_result(ui, &data, result, save, &active, &revision)
    }
}

fn send_action(
    ui: &AppWindow,
    observer: &ScheduledObserver,
    data: Arc<Mutex<PageData>>,
    command: Command,
    runtime: &impl Runtime,
) {
    if begin_action(ui, &data, &observer.revision) {
        runtime.submit(
            ui,
            CommandJob {
                command,
                data,
                active: Arc::downgrade(&observer.active),
                revision: Arc::clone(&observer.revision),
            },
        );
    }
}

fn export_log(
    path: &std::path::Path,
    text: &str,
    write: impl FnOnce(&std::path::Path, &str) -> std::io::Result<()>,
) -> Result<(), String> {
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "scheduled_tasks_gui", event = "log_export_started", operation_id = %request_id, request_id = %request_id, attempt = 1, path = %path.display(), bytes = text.len(), "开始导出任务日志");
    write(path, text).map(|()| {
        tracing::info!(component = "scheduled_tasks_gui", event = "log_export_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, "任务日志已导出");
    }).map_err(|error| {
        tracing::error!(component = "scheduled_tasks_gui", event = "log_export_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, error_type = ?error.kind(), error_code = ?error.raw_os_error(), "任务日志导出失败");
        format!("导出日志失败：{error}")
    })
}

const TASK_NOT_FOUND: &str = "任务不存在，请刷新后重试";
const DAMAGED_TASK: &str = "任务配置损坏，只能禁用、删除或查看历史";

fn task_command(
    ui: &AppWindow,
    data: &Mutex<PageData>,
    id: &str,
    action: impl FnOnce(i64) -> Result<Command, &'static str>,
) -> Option<Command> {
    let id = id.parse::<i64>().ok()?;
    match action(id) {
        Ok(command) => Some(command),
        Err(error) => {
            action_error(ui, data, error.into());
            None
        }
    }
}

impl PageData {
    fn task(&self, id: i64) -> Result<&scheduled::TaskStatus, &'static str> {
        self.tasks
            .iter()
            .find(|entry| entry.task.id == id)
            .ok_or(TASK_NOT_FOUND)
    }

    fn delete(&self, id: i64) -> Result<Command, &'static str> {
        if self.task(id).is_ok_and(|entry| entry.running) {
            return Err("任务正在运行，请先停止本次执行");
        }
        Ok(Command::Delete(id))
    }

    fn toggle(&self, id: i64) -> Result<Command, &'static str> {
        let entry = self.task(id)?;
        if !entry.task.enabled && entry.current_status == "配置损坏" {
            return Err(DAMAGED_TASK);
        }
        Ok(Command::Toggle(id, !entry.task.enabled))
    }

    fn can_export(&self, selected_run: &str) -> bool {
        self.loaded_log.is_some() && selected_run.parse::<i64>().ok() == self.loaded_log
    }
}

enum Input {
    New,
    Edit(SharedString),
    Save,
    Browse,
    Delete(SharedString),
    Toggle(SharedString),
    Run(SharedString),
    Stop(SharedString, SharedString),
    ShowLogs(SharedString),
    SelectRun(SharedString),
    Export,
}

trait Dialogs {
    fn directory(&self, ui: &AppWindow, entered: &str, choice: DirectoryChoice);
    fn export_path(&self, entered: &str) -> Option<PathBuf>;
}

impl Dialogs for Desktop {
    fn directory(&self, ui: &AppWindow, entered: &str, choice: DirectoryChoice) {
        super::pick_directory(ui, "选择任务工作目录", entered, choice);
    }

    fn export_path(&self, entered: &str) -> Option<PathBuf> {
        choose_log_path(
            entered,
            super::task_flow::directory_dialog_start,
            log_dialog,
        )
    }
}

#[derive(Default)]
struct Page {
    data: Arc<Mutex<PageData>>,
    editor: Cell<(i64, bool)>,
    draft_revision: Rc<Cell<u64>>,
}

impl Page {
    fn input(
        &self,
        ui: &AppWindow,
        input: Input,
        dialogs: &impl Dialogs,
        active: &ActiveObservation,
        revision: &AtomicU64,
    ) -> Option<Command> {
        let data = self.data.as_ref();
        if matches!(&input, Input::New | Input::Edit(_) | Input::Save) {
            self.draft_revision.set(self.draft_revision.get().wrapping_add(1));
        }
        match input {
            Input::New => new_draft(ui, data, &self.editor),
            Input::Edit(id) => edit_draft(ui, data, &self.editor, id.as_str()),
            Input::Save => return prepare_save(ui, data, &self.editor),
            Input::Browse => {
                let entered = ui.get_scheduled_directory();
                let revision = self.draft_revision.clone();
                let draft = revision.get();
                dialogs.directory(ui, entered.clone().as_str(), DirectoryChoice::new(
                    move |ui| revision.get() == draft && ui.get_scheduled_editor_open()
                        && ui.get_scheduled_directory() == entered,
                    |ui, path| ui.set_scheduled_directory(path.to_string_lossy().as_ref().into()),
                ));
            }
            Input::Delete(id) => {
                return task_command(ui, data, id.as_str(), |id| lock(data).delete(id))
            }
            Input::Toggle(id) => {
                return task_command(ui, data, id.as_str(), |id| lock(data).toggle(id))
            }
            Input::Run(id) => {
                return task_command(ui, data, id.as_str(), |id| {
                    if lock(data).task(id).is_ok_and(|task| task.current_status == "配置损坏") {
                        Err(DAMAGED_TASK)
                    } else {
                        Ok(Command::Run(id))
                    }
                })
            }
            Input::Stop(id, run) => return Some(Command::Stop(id.parse().ok()?, run.parse().ok()?)),
            Input::ShowLogs(id) => {
                show_logs(ui, data, id);
                revision.fetch_add(1, Ordering::Relaxed);
                refresh(ui, active, revision);
            }
            Input::SelectRun(id) => {
                select_run(ui, data, id);
                revision.fetch_add(1, Ordering::Relaxed);
                refresh(ui, active, revision);
            }
            Input::Export => return prepare_export(ui, data, |dir| dialogs.export_path(dir)),
        }
        None
    }
}

struct ObservationJob {
    worker: ObservationWorker,
    data: Arc<Mutex<PageData>>,
    revision: Arc<AtomicU64>,
}

struct ObservationReply {
    visible: Weak<()>,
    data: Arc<Mutex<PageData>>,
    revision: Arc<AtomicU64>,
    observed_revision: u64,
    message: Message,
}

impl ObservationReply {
    fn apply(self, ui: &AppWindow) {
        apply_observation(
            ui,
            &self.data,
            &self.visible,
            &self.revision,
            self.observed_revision,
            self.message,
        );
    }
}

impl ObservationJob {
    fn reply(&self, observed_revision: u64, message: Message) -> ObservationReply {
        ObservationReply {
            visible: self.worker.visible.clone(),
            data: Arc::clone(&self.data),
            revision: Arc::clone(&self.revision),
            observed_revision,
            message,
        }
    }

    fn run<Db: TaskSource>(
        &self,
        mut wait: impl FnMut(&mpsc::Receiver<()>) -> bool,
        open: impl FnMut() -> Result<Db, String>,
        mut publish: impl FnMut(ObservationReply) -> bool,
    ) {
        observe(
            &self.revision,
            &self.worker.visible,
            &self.worker.request,
            || wait(&self.worker.wake),
            open,
            |revision, message| publish(self.reply(revision, message)),
        );
    }
}

trait Runtime: Dialogs + Clone + 'static {
    fn startup(
        &self,
        ui: &AppWindow,
        data: Arc<Mutex<PageData>>,
    ) -> Option<std::thread::JoinHandle<()>>;
    fn submit(&self, ui: &AppWindow, job: CommandJob);
    fn observe(&self, ui: &AppWindow, job: ObservationJob);
}

#[derive(Clone, Copy)]
struct Desktop;

impl Runtime for Desktop {
    fn startup(
        &self,
        ui: &AppWindow,
        data: Arc<Mutex<PageData>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        #[cfg(windows)]
        {
            let _ = (ui, data);
            None
        }
        #[cfg(not(windows))]
        Some(start_service(ui, data))
    }

    fn submit(&self, ui: &AppWindow, job: CommandJob) {
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let finish = job.run(&Scheduler);
            let _ = weak.upgrade_in_event_loop(move |ui| finish(&ui));
        });
    }

    fn observe(&self, ui: &AppWindow, job: ObservationJob) {
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            job.run(
                |wake| wake.recv().is_ok(),
                scheduled::Observer::open,
                |reply| {
                    weak.upgrade_in_event_loop(move |ui| reply.apply(&ui))
                        .is_ok()
                },
            );
        });
    }
}

pub(super) fn wire_scheduled_tasks(ui: &AppWindow) -> Rc<ScheduledObserver> {
    wire_with(ui, Desktop)
}

fn wire_with(ui: &AppWindow, runtime: impl Runtime) -> Rc<ScheduledObserver> {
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
    let page = Rc::new(Page::default());
    let observer = Rc::new(ScheduledObserver {
        startup: runtime.startup(ui, Arc::clone(&page.data)),
        timer: slint::Timer::default(),
        active: Arc::default(),
        revision: Arc::default(),
    });
    ui.set_scheduled_status("正在连接独立后台…".into());
    let input = {
        let weak = ui.as_weak();
        let observer = Rc::downgrade(&observer);
        let page = Rc::clone(&page);
        let runtime = runtime.clone();
        Rc::new(move |intent| {
            if let (Some(ui), Some(observer)) = (weak.upgrade(), observer.upgrade()) {
                if let Some(command) =
                    page.input(&ui, intent, &runtime, &observer.active, &observer.revision)
                {
                    send_action(&ui, &observer, Arc::clone(&page.data), command, &runtime);
                }
            }
        })
    };
    ui.on_scheduled_new({
        let input = Rc::clone(&input);
        move || input(Input::New)
    });
    ui.on_scheduled_edit({
        let input = Rc::clone(&input);
        move |id| input(Input::Edit(id))
    });
    ui.on_scheduled_save({
        let input = Rc::clone(&input);
        move || input(Input::Save)
    });
    ui.on_scheduled_browse({
        let input = Rc::clone(&input);
        move || input(Input::Browse)
    });
    ui.on_scheduled_delete({
        let input = Rc::clone(&input);
        move |id| input(Input::Delete(id))
    });
    ui.on_scheduled_toggle({
        let input = Rc::clone(&input);
        move |id| input(Input::Toggle(id))
    });
    ui.on_scheduled_run({
        let input = Rc::clone(&input);
        move |id| input(Input::Run(id))
    });
    ui.on_scheduled_stop({
        let input = Rc::clone(&input);
        move |id, run| input(Input::Stop(id, run))
    });
    ui.on_scheduled_show_logs({
        let input = Rc::clone(&input);
        move |id| input(Input::ShowLogs(id))
    });
    ui.on_scheduled_select_run({
        let input = Rc::clone(&input);
        move |id| input(Input::SelectRun(id))
    });
    ui.on_scheduled_export_log(move || input(Input::Export));

    let visibility = {
        let observer = Rc::downgrade(&observer);
        let weak = ui.as_weak();
        move |visible: bool| {
            let (Some(ui), Some(observer)) = (weak.upgrade(), observer.upgrade()) else {
                return;
            };
            let worker = match change_visibility(&observer.active, observing(&ui), visible) {
                VisibilityChange::Ignore => return,
                VisibilityChange::Leave => {
                    observer.timer.stop();
                    return;
                }
                VisibilityChange::Enter(worker) => worker,
            };
            runtime.observe(
                &ui,
                ObservationJob {
                    worker,
                    data: Arc::clone(&page.data),
                    revision: Arc::clone(&observer.revision),
                },
            );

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
    visibility(observing(ui));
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
    if !observing(ui)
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
                    period: if entry.current_status == "配置损坏" {
                        "—".into()
                    } else {
                        let unit = if entry.task.unit == IntervalUnit::Hours { "小时" } else { "分钟" };
                        format!("每 {} {unit}", entry.task.interval).into()
                    },
                    enabled: entry.task.enabled,
                    running: entry.running,
                    run_id: entry.running_run.map_or_else(SharedString::default, |id| id.to_string().into()),
                    state: entry.current_status.clone().into(),
                    result: entry.last_result.clone().into(),
                    next_run: entry.next_run.map_or_else(|| "—".into(), timestamp).into(),
                })
                .collect::<Vec<_>>();
            if !ui.get_scheduled_rows().iter().eq(rows.iter().cloned()) {
                ui.set_scheduled_rows(Rc::new(VecModel::from(rows)).into());
            }
            if let Some(entry) = selection(ui).0.and_then(|id| {
                snapshot.tasks.iter().find(|task| task.task.id == id)
            }) {
                ui.set_scheduled_log_title(entry.task.name.as_str().into());
            }
            lock(data).tasks = snapshot.tasks;
            status_error(ui, data, None);
        }
        Message::Snapshot(Err(error)) => {
            ui.set_scheduled_status("后台状态未知".into());
            status_error(ui, data, Some(error));
        }
        Message::History(id, result) if selection(ui).0 == Some(id) => match result {
            Ok(records) => {
                let evicted = selection(ui).1.is_some_and(|selected| {
                    !records.iter().any(|record| record.id == selected)
                });
                if evicted {
                    lock(data).loaded_log = None;
                    ui.set_scheduled_selected_run("".into());
                    ui.set_scheduled_log_text("执行记录已淘汰，请重新选择".into());
                }
                observation_error(ui, data, |errors| {
                    errors.history = None;
                    if evicted {
                        errors.log = None;
                    }
                });
                let rows = records
                    .iter()
                    .map(|record| ScheduledRunRow {
                        id: record.id.to_string().into(),
                        summary: format!(
                            "{} · {} · {}{}",
                            timestamp(record.started_at),
                            record.trigger,
                            record.status,
                            if record.truncated { " · 输出已截断" } else { "" }
                        )
                        .into(),
                    })
                    .collect::<Vec<_>>();
                if !ui.get_scheduled_runs().iter().eq(rows.iter().cloned()) {
                    ui.set_scheduled_runs(Rc::new(VecModel::from(rows)).into());
                }
            }
            Err(error) => observation_error(ui, data, |errors| errors.history = Some(error)),
        },
        Message::Log(id, result) if selection(ui).1 == Some(id) => match result {
            Ok(log) => {
                observation_error(ui, data, |errors| errors.log = None);
                lock(data).loaded_log = Some(id);
                ui.set_scheduled_log_text(log_text(&log).into());
            }
            Err(error) => {
                lock(data).loaded_log = None;
                ui.set_scheduled_log_text("日志读取失败".into());
                observation_error(ui, data, |errors| errors.log = Some(error));
            }
        },
        Message::History(_, _) | Message::Log(_, _) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_input() -> Draft<'static> {
        Draft {
            name: "归档",
            command: "echo report",
            directory: "work",
            interval: " 12 ",
            unit: 1,
            enabled: true,
            shell: 1,
            environment: "Z = first=a\n\nALL= 保留空格  \r\n",
            timeout: " 90 ",
        }
    }

    fn task(id: i64, running: bool) -> scheduled::TaskStatus {
        scheduled::TaskStatus {
            task: draft_input().task(id).unwrap(),
            running,
            running_run: running.then_some(99),
            current_status: "执行中".into(),
            last_result: "上次成功".into(),
            next_run: Some(1000),
        }
    }

    fn run_log(id: i64) -> RunLog {
        RunLog {
            record: RunRecord {
                id,
                task_id: 7,
                started_at: 0,
                ended_at: Some(1000),
                duration_ms: Some(50),
                trigger: "手动".into(),
                status: "失败".into(),
                exit_code: Some(7),
                command: "echo report".into(),
                working_directory: "work".into(),
                truncated: true,
                launch_failure: None,
            },
            stdout: "截止这里".into(),
            stderr: "退出".into(),
        }
    }

    #[test]
    fn interrupted_log_does_not_imply_the_command_is_still_running() {
        let mut log = run_log(1);
        log.record.status = "中断".into();
        log.record.ended_at = None;
        log.record.duration_ms = None;
        log.record.exit_code = None;
        let text = log_text(&log);
        assert!(text.contains("结束时间：未知\n耗时：未知"));
        assert!(text.contains("状态：中断\n退出码：不可用"));
        assert!(!text.contains("尚未结束"));
    }

    #[test]
    fn launch_failure_diagnosis_is_visible_and_exportable_without_an_exit_code() {
        let mut log = run_log(1);
        log.record.exit_code = None;
        log.record.launch_failure = Some("无法创建进程，请检查工作目录（系统错误码 267）".into());
        let text = log_text(&log);
        assert!(text.contains("退出码：不可用\n启动失败：无法创建进程，请检查工作目录（系统错误码 267）"));
    }

    #[test]
    fn scheduled_form_preserves_values_and_normalizes_only_variable_names() {
        let task = draft_input().task(19).unwrap();
        assert_eq!(task.id, 19);
        assert_eq!(
            (
                task.name.as_str(),
                task.command.as_str(),
                task.working_directory.as_str()
            ),
            ("归档", "echo report", "work")
        );
        assert_eq!(
            (task.interval, task.unit, task.timeout_seconds),
            (12, IntervalUnit::Hours, Some(90))
        );
        assert!(task.enabled);
        assert_eq!(task.shell, "powershell.exe");
        assert_eq!(task.environment["ALL"], " 保留空格  ");
        assert_eq!(task.environment["Z"], " first=a");
        let text = environment_text(&task.environment);
        assert_eq!(parse_environment(&text).unwrap(), task.environment);

        let task = Draft {
            shell: 0,
            unit: 0,
            timeout: " ",
            environment: "\n",
            ..draft_input()
        }
        .task(0)
        .unwrap();
        assert_eq!(task.unit, IntervalUnit::Minutes);
        assert_eq!(task.shell, "cmd.exe");
        assert_eq!(task.timeout_seconds, None);
        assert!(task.environment.is_empty());
    }

    #[test]
    fn invalid_form_explains_which_value_cannot_be_saved() {
        for environment in [
            "no_equals",
            " =x",
            "KEY=one\n KEY=two",
            "Path=one\n PATH=two",
            "K\0EY=x",
            "KEY=\0x",
        ] {
            let error = Draft {
                environment,
                ..draft_input()
            }
            .task(0)
            .unwrap_err();
            assert!(error.contains("环境变量"), "{environment:?}: {error}");
        }
        let error = Draft {
            interval: "1.5",
            ..draft_input()
        }
        .task(0)
        .unwrap_err();
        assert!(error.starts_with("周期"));
        for timeout in ["0", "18446744073709551616"] {
            let error = Draft {
                timeout,
                ..draft_input()
            }
            .task(0)
            .unwrap_err();
            assert!(error.starts_with("超时"));
        }
    }

    #[derive(Default)]
    struct PickPaths {
        directory: std::cell::RefCell<Option<PathBuf>>,
        export: std::cell::RefCell<Option<PathBuf>>,
        export_start: std::cell::RefCell<Option<PathBuf>>,
        accessible_directory: std::cell::RefCell<Option<PathBuf>>,
    }

    impl Dialogs for PickPaths {
        fn directory(&self, ui: &AppWindow, _: &str, choice: DirectoryChoice) {
            if let Some(path) = self.directory.borrow_mut().take() {
                choice.commit(ui, path);
            }
        }

        fn export_path(&self, entered: &str) -> Option<PathBuf> {
            choose_log_path(
                entered,
                |entered| {
                    self.accessible_directory
                        .borrow()
                        .as_ref()
                        .filter(|path| path.as_os_str() == std::ffi::OsStr::new(entered))
                        .cloned()
                },
                |start| {
                    self.export_start
                        .replace(start.map(std::path::Path::to_path_buf));
                    self.export.borrow_mut().take()
                },
            )
        }
    }

    #[derive(Default)]
    struct ControlledRuntime {
        paths: PickPaths,
        actions: Replies,
        jobs: std::cell::RefCell<std::collections::VecDeque<CommandJob>>,
        observations: std::cell::RefCell<Vec<ObservationJob>>,
        startup_data: std::cell::RefCell<Option<Arc<Mutex<PageData>>>>,
    }

    impl Dialogs for Rc<ControlledRuntime> {
        fn directory(&self, ui: &AppWindow, entered: &str, choice: DirectoryChoice) {
            self.paths.directory(ui, entered, choice)
        }

        fn export_path(&self, entered: &str) -> Option<PathBuf> {
            self.paths.export_path(entered)
        }
    }

    impl Runtime for Rc<ControlledRuntime> {
        fn startup(
            &self,
            _: &AppWindow,
            data: Arc<Mutex<PageData>>,
        ) -> Option<std::thread::JoinHandle<()>> {
            self.startup_data.replace(Some(data));
            None
        }

        fn submit(&self, _: &AppWindow, job: CommandJob) {
            self.jobs.borrow_mut().push_back(job);
        }

        fn observe(&self, _: &AppWindow, job: ObservationJob) {
            self.observations.borrow_mut().push(job);
        }
    }

    impl ControlledRuntime {
        fn complete(&self, ui: &AppWindow) {
            let job = self.jobs.borrow_mut().pop_front().unwrap();
            job.run(&self.actions)(ui);
        }

        fn deliver(&self, ui: &AppWindow, page: usize, message: Message) {
            let observations = self.observations.borrow();
            let job = &observations[page];
            job.reply(job.revision.load(Ordering::Relaxed), message)
                .apply(ui);
        }

        fn snapshot(&self, ui: &AppWindow, tasks: Vec<scheduled::TaskStatus>) {
            self.deliver(
                ui,
                0,
                Message::Snapshot(Ok(Snapshot {
                    running: true,
                    pid: Some(1),
                    tasks,
                })),
            );
        }

        fn finish_startup(&self, ui: &AppWindow, result: Result<(), &str>) {
            check_startup(
                || result.map_err(str::to_owned),
                |error| {
                    report_start_failure(ui, self.startup_data.borrow().as_ref().unwrap(), error)
                },
            );
        }
    }

    fn controller() -> (AppWindow, Rc<ControlledRuntime>, Rc<ScheduledObserver>) {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        let runtime = Rc::new(ControlledRuntime::default());
        let observer = wire_with(&view, Rc::clone(&runtime));
        (view, runtime, observer)
    }

    #[test]
    fn editing_and_creating_tasks_keep_distinct_identifiers_and_field_contents() {
        let (view, runtime, _observer) = controller();
        let mut entry = task(31, false);
        entry.task.shell = "PowerShell.EXE".into();
        runtime.snapshot(&view, vec![entry]);
        view.set_scheduled_advanced(true);
        view.invoke_scheduled_edit("31".into());
        assert!(view.get_scheduled_editor_open());
        assert!(!view.get_scheduled_advanced());
        assert_eq!(view.get_scheduled_shell(), 1);
        assert_eq!(view.get_scheduled_timeout().as_str(), "90");
        assert_eq!(view.get_scheduled_directory().as_str(), "work");

        view.set_scheduled_interval("zero".into());
        view.invoke_scheduled_save();
        assert!(!view.get_scheduled_pending());
        assert!(view.get_scheduled_error().contains("周期"));
        view.invoke_scheduled_edit("32".into());
        assert_eq!(view.get_scheduled_error().as_str(), TASK_NOT_FOUND);
        view.invoke_scheduled_edit("invalid".into());
        assert_eq!(view.get_scheduled_error().as_str(), TASK_NOT_FOUND);
        view.invoke_scheduled_browse();
        assert_eq!(
            view.get_scheduled_directory().as_str(),
            "work",
            "取消浏览保留输入"
        );

        let path = PathBuf::from(r"D:\项目\文档");
        runtime.paths.directory.replace(Some(path.clone()));
        view.invoke_scheduled_browse();
        view.set_scheduled_interval("3".into());
        view.invoke_scheduled_save();
        assert!(view.get_scheduled_pending());
        let jobs = runtime.jobs.borrow();
        let Command::Save(saved, update_enabled) = &jobs.front().unwrap().command else {
            panic!("应保存编辑后的原任务")
        };
        assert!(!update_enabled, "仅编辑内容不覆盖启用开关");
        assert_eq!((saved.id, saved.interval), (31, 3));
        assert_eq!(saved.environment["Z"], " first=a");
        assert_eq!(
            saved.working_directory.as_str(),
            path.to_string_lossy().as_ref()
        );
        drop(jobs);

        runtime.actions.operation_error.set(Some("数据库只读"));
        runtime.complete(&view);
        assert!(view.get_scheduled_editor_open());
        assert_eq!(view.get_scheduled_error().as_str(), "数据库只读");
        runtime.actions.operation_error.set(None);
        view.invoke_scheduled_save();
        runtime.complete(&view);
        assert!(!view.get_scheduled_editor_open());
        assert!(view.get_scheduled_error().is_empty());

        view.invoke_scheduled_new();
        assert!(view.get_scheduled_timeout().is_empty());
        assert!(view.get_scheduled_environment().is_empty());
        assert!(!view.get_scheduled_enabled());
        view.invoke_scheduled_save();
        let jobs = runtime.jobs.borrow();
        let Command::Save(saved, _) = &jobs.front().unwrap().command else {
            panic!("应创建新任务")
        };
        assert_eq!(
            (saved.id, saved.interval, saved.unit),
            (0, 1, IntervalUnit::Minutes)
        );
        assert_eq!(saved.shell, "cmd.exe");
        drop(jobs);
        runtime.complete(&view);
    }

    #[test]
    fn changing_log_selection_blocks_export_until_matching_log_is_ready() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        view.set_scheduled_directory("work".into());
        let data = Mutex::new(PageData::default());
        let revision = AtomicU64::new(0);
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        let apply = |message| apply_observation(&view, &data, &visible, &revision, 0, message);

        show_logs(&view, &data, "7".into());
        assert_eq!(view.get_scheduled_log_text().as_str(), "请选择执行记录");
        select_run(&view, &data, "10".into());
        assert_eq!(view.get_scheduled_log_text().as_str(), "正在读取日志…");
        assert!(prepare_export(&view, &data, |_| panic!("尚未加载不能打开导出窗口")).is_none());
        apply(Message::Log(10, Ok(run_log(10))));
        assert!(
            prepare_export(&view, &data, |_| None).is_none(),
            "取消不启动导出"
        );
        let path = PathBuf::from("日志.txt");
        let command = prepare_export(&view, &data, |dir| {
            assert_eq!(dir, "work");
            Some(path.clone())
        });
        assert!(
            matches!(command, Some(Command::Export(target, text)) if target == path && text.ends_with("退出"))
        );

        apply(Message::History(7, Ok(vec![run_log(10).record])));
        assert_eq!(view.get_scheduled_runs().row_count(), 1);
        show_logs(&view, &data, "8".into());
        assert_eq!(view.get_scheduled_runs().row_count(), 0);
        assert_eq!(selection(&view), (Some(8), None));
        assert!(view.get_scheduled_error().is_empty());
        assert!(prepare_export(&view, &data, |_| panic!("换任务后不能导出旧日志")).is_none());
    }

    #[test]
    fn export_writes_the_log_requested_before_the_dialog_was_opened() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        let data = Mutex::new(PageData::default());
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        let revision = AtomicU64::new(1);
        show_logs(&view, &data, "7".into());
        select_run(&view, &data, "10".into());
        let first = run_log(10);
        let original = log_text(&first);
        apply_observation(
            &view,
            &data,
            &visible,
            &revision,
            1,
            Message::Log(10, Ok(first)),
        );

        let command = prepare_export(&view, &data, |_| {
            // 模拟阻塞在选择保存路径时，已经排队的日志刷新返回错误。
            apply_observation(
                &view,
                &data,
                &visible,
                &revision,
                1,
                Message::Log(10, Err("日志已淘汰".into())),
            );
            Some(PathBuf::from("日志.txt"))
        });
        assert_eq!(view.get_scheduled_log_text().as_str(), "日志读取失败");
        assert!(matches!(command, Some(Command::Export(_, text)) if text == original));
    }

    #[test]
    fn observation_recovers_without_overwriting_an_editor_error() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        let data = Mutex::new(PageData::default());
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        let revision = AtomicU64::new(0);
        let apply = |message| apply_observation(&view, &data, &visible, &revision, 0, message);
        let recovered = || {
            Message::Snapshot(Ok(Snapshot {
                running: true,
                pid: Some(1),
                tasks: Vec::new(),
            }))
        };

        apply(Message::Snapshot(Err("数据库忙".into())));
        assert_eq!(view.get_scheduled_error().as_str(), "数据库忙");
        apply(recovered());
        assert!(
            view.get_scheduled_error().is_empty(),
            "恢复后不能保留旧故障"
        );

        new_draft(&view, &data, &Cell::new((0, false)));
        view.set_scheduled_interval("不合法".into());
        assert!(prepare_save(&view, &data, &Cell::new((0, false))).is_none());
        apply(Message::Snapshot(Err("数据库忙".into())));
        assert_eq!(view.get_scheduled_status().as_str(), "后台状态未知");
        apply(recovered());
        assert!(
            view.get_scheduled_error().as_str().starts_with("周期"),
            "轮询不可掩盖编辑错误"
        );
    }

    #[test]
    fn pending_action_defers_observation_and_failed_save_keeps_the_editor_open() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        view.set_scheduled_log_open(true);
        view.set_scheduled_editor_open(true);
        let revision = AtomicU64::new(0);
        let observation = Mutex::new(None);
        let data = Mutex::new(PageData::default());
        let worker = start_observation(&observation).unwrap();
        assert!(
            start_observation(&observation).is_none(),
            "同一页面只能持有一个观察者"
        );
        let receiver = &worker.wake;

        view.set_scheduled_selected("7".into());
        view.set_scheduled_selected_run("8".into());
        assert!(begin_action(&view, &data, &revision));
        assert!(!begin_action(&view, &data, &revision), "不能重复提交");
        refresh(&view, &observation, &revision);
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

        finish_action(&view, &data, Err("周期不合法".into()), true);
        assert!(view.get_scheduled_editor_open());
        assert_eq!(view.get_scheduled_error().as_str(), "周期不合法");
        refresh(&view, &observation, &revision);
        view.set_scheduled_selected_run("9".into());
        refresh(&view, &observation, &revision);
        receiver.try_recv().unwrap();
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        {
            let request = worker.request.upgrade().unwrap();
            let request = lock(&request);
            assert_eq!(
                request.selection,
                (Some(7), Some(9)),
                "合并唤醒保留最后一次选择"
            );
            assert_eq!(request.revision, revision.load(Ordering::Relaxed));
        }

        assert!(begin_action(&view, &data, &revision));
        assert!(view.get_scheduled_error().is_empty());
        finish_action(&view, &data, Ok(()), false);
        assert!(view.get_scheduled_editor_open(), "非保存命令不应关闭编辑器");
        assert!(begin_action(&view, &data, &revision));
        finish_action(&view, &data, Ok(()), true);
        assert!(!view.get_scheduled_editor_open());
        view.set_active_page(PageKey::Organizer);
        refresh(&view, &observation, &revision);
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        *lock(&observation) = None;
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(worker.visible.upgrade().is_none());
        assert!(worker.request.upgrade().is_none());
    }

    #[test]
    fn late_startup_failure_does_not_discard_an_action_error_or_block_its_refresh() {
        let (view, runtime, observer) = controller();
        runtime.finish_startup(&view, Err("启动失败"));
        assert_eq!(view.get_scheduled_error().as_str(), "启动失败");

        view.invoke_scheduled_new();
        view.invoke_scheduled_save();
        runtime.finish_startup(&view, Err("正在操作时的旧结果"));
        assert!(view.get_scheduled_error().is_empty());
        runtime.actions.operation_error.set(Some("保存失败"));
        runtime.complete(&view);
        runtime.finish_startup(&view, Ok(()));
        runtime.finish_startup(&view, Err("滞后的启动失败"));
        assert_eq!(view.get_scheduled_error().as_str(), "保存失败");
        assert!(!view.get_scheduled_pending());

        runtime.actions.operation_error.set(None);
        view.invoke_scheduled_save();
        drop(observer);
        runtime.complete(&view);
        assert!(
            view.get_scheduled_error().is_empty(),
            "观察页销毁后仍接收操作终态"
        );
        assert!(!view.get_scheduled_editor_open());
    }

    #[test]
    fn manual_execution_is_not_queued_if_scheduler_startup_fails() {
        let (view, runtime, _observer) = controller();
        runtime.actions.startup_error.set(Some("后台启动失败"));
        view.invoke_scheduled_run("17".into());
        view.invoke_scheduled_run("17".into());
        runtime.complete(&view);
        assert_eq!(view.get_scheduled_error().as_str(), "后台启动失败");
        assert!(
            runtime.actions.requests.borrow().is_empty(),
            "未启动后台，不得排队手动执行"
        );
        assert!(!view.get_scheduled_pending());

        runtime.actions.startup_error.set(None);
        runtime.actions.operation_error.set(Some("任务已删除"));
        view.invoke_scheduled_run("18".into());
        runtime.complete(&view);
        assert_eq!(view.get_scheduled_error().as_str(), "任务已删除");
        assert_eq!(
            *runtime.actions.requests.borrow(),
            ["run:18"],
            "不能处理上次忙时忽略的命令"
        );
    }

    #[derive(Default)]
    struct Replies {
        startup_error: Cell<Option<&'static str>>,
        operation_error: Cell<Option<&'static str>>,
        requests: std::cell::RefCell<Vec<String>>,
        writes: std::cell::RefCell<Vec<(PathBuf, String)>>,
        write_error: Cell<Option<std::io::ErrorKind>>,
    }

    impl Replies {
        fn reply(&self, request: String) -> Result<(), String> {
            self.requests.borrow_mut().push(request);
            self.operation_error
                .get()
                .map_or(Ok(()), |error| Err(error.into()))
        }
    }

    impl CommandIo for Replies {
        fn save(&self, task: &Task, _update_enabled: bool) -> Result<(), String> {
            self.reply(format!("save:{}:{}", task.id, task.interval))
        }
        fn delete(&self, id: i64) -> Result<(), String> {
            self.reply(format!("delete:{id}"))
        }
        fn toggle(&self, id: i64, enabled: bool) -> Result<(), String> {
            self.reply(format!("toggle:{id}:{enabled}"))
        }
        fn ensure_started(&self) -> Result<(), String> {
            self.startup_error
                .get()
                .map_or(Ok(()), |error| Err(error.into()))
        }
        fn run(&self, id: i64) -> Result<(), String> {
            self.reply(format!("run:{id}"))
        }
        fn stop(&self, id: i64, run_id: i64) -> Result<(), String> {
            self.reply(format!("stop:{id}:{run_id}"))
        }

        fn write_log(&self, path: &std::path::Path, text: &str) -> std::io::Result<()> {
            if let Some(error) = self.write_error.get() {
                return Err(error.into());
            }
            self.writes
                .borrow_mut()
                .push((path.to_owned(), text.into()));
            Ok(())
        }
    }

    #[test]
    fn damaged_task_cannot_be_edited_started_or_reenabled() {
        let (view, runtime, _observer) = controller();
        let mut damaged = task(7, false);
        damaged.current_status = "配置损坏".into();
        damaged.task.enabled = true;
        runtime.snapshot(&view, vec![damaged.clone()]);
        assert_eq!(
            view.get_scheduled_rows()
                .row_data(0)
                .unwrap()
                .period
                .as_str(),
            "—"
        );
        view.invoke_scheduled_edit("7".into());
        assert!(!view.get_scheduled_editor_open());
        view.invoke_scheduled_run("7".into());
        assert!(!view.get_scheduled_pending());
        view.invoke_scheduled_toggle("7".into());
        runtime.complete(&view);
        damaged.task.enabled = false;
        runtime.snapshot(&view, vec![damaged]);
        view.invoke_scheduled_toggle("7".into());
        assert!(!view.get_scheduled_pending());
        view.invoke_scheduled_delete("7".into());
        runtime.complete(&view);
        assert_eq!(
            *runtime.actions.requests.borrow(),
            ["toggle:7:false", "delete:7"]
        );
    }

    #[test]
    fn disabling_and_stopping_are_independent_and_deletion_waits_for_a_new_snapshot() {
        let (view, runtime, _observer) = controller();
        runtime.snapshot(&view, vec![task(7, true)]);

        view.invoke_scheduled_toggle("7".into());
        runtime.complete(&view);
        view.invoke_scheduled_delete("7".into());
        assert!(
            !view.get_scheduled_pending(),
            "关掉后续调度不能当成本轮已停止"
        );
        assert!(view.get_scheduled_error().as_str().contains("先停止"));

        let mut disabled = task(7, true);
        disabled.task.enabled = false;
        runtime.snapshot(&view, vec![disabled.clone()]);
        let row = view.get_scheduled_rows().row_data(0).unwrap();
        assert!(!row.enabled && row.running);
        view.invoke_scheduled_stop(row.id, row.run_id);
        runtime.complete(&view);
        view.invoke_scheduled_delete("7".into());
        assert!(!view.get_scheduled_pending(), "已请求停止仍需等待后台确认");
        disabled.running = false;
        disabled.running_run = None;
        runtime.snapshot(&view, vec![disabled]);
        view.invoke_scheduled_delete("7".into());
        runtime.complete(&view);
        assert!(view.get_scheduled_error().is_empty());
        assert_eq!(
            *runtime.actions.requests.borrow(),
            ["toggle:7:false", "stop:7:99", "delete:7"]
        );
    }

    #[test]
    fn leaving_and_returning_does_not_apply_the_previous_pages_observation() {
        let (view, runtime, observer) = controller();
        let collect = |page: usize| {
            let mut replies = Vec::new();
            runtime.observations.borrow()[page].run(
                |wake| wake.try_recv().is_ok(),
                || {
                    Ok(Source {
                        list_result: Ok(Snapshot {
                            running: true,
                            pid: Some(42),
                            tasks: vec![task(7, false)],
                        }),
                    })
                },
                |reply| {
                    replies.push(reply);
                    true
                },
            );
            replies
        };
        runtime.snapshot(&view, vec![task(7, false)]);
        view.invoke_scheduled_show_logs("7".into());
        assert_eq!(view.get_scheduled_log_title().as_str(), "归档");
        view.invoke_scheduled_select_run("10".into());
        view.invoke_scheduled_visible_changed(false);
        for reply in collect(0) {
            reply.apply(&view);
        }
        assert!(
            view.get_scheduled_log_text().as_str().ends_with("退出"),
            "迟到的隐藏通知不能使当前结果失效"
        );

        view.invoke_scheduled_select_run("10".into());
        let queued = collect(0);
        view.set_active_page(PageKey::Organizer);
        view.invoke_scheduled_visible_changed(false);
        view.set_active_page(PageKey::ScheduledTasks);
        view.invoke_scheduled_visible_changed(true);
        assert_eq!(view.get_scheduled_log_title().as_str(), "归档", "回页未等轮询也显示原任务名");
        for reply in queued {
            reply.apply(&view);
        }
        assert_eq!(view.get_scheduled_log_text().as_str(), "正在读取日志…");
        for reply in collect(1) {
            reply.apply(&view);
        }
        assert!(view.get_scheduled_log_text().as_str().ends_with("退出"));
        assert_eq!(
            view.get_scheduled_runs().row_data(0).unwrap().id.as_str(),
            "10"
        );

        view.invoke_scheduled_select_run("10".into());
        let queued_at_exit = collect(1);
        drop(observer);
        for reply in queued_at_exit {
            reply.apply(&view);
        }
        assert_eq!(
            view.get_scheduled_log_text().as_str(),
            "正在读取日志…",
            "退出时已排队的结果不得再显示"
        );
    }

    #[test]
    fn snapshot_controls_task_actions_and_failed_poll_keeps_last_known_tasks() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        let data = Mutex::new(PageData::default());
        let revision = AtomicU64::new(1);
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        let apply = |message| apply_observation(&view, &data, &visible, &revision, 1, message);

        let running = task(7, true);
        let mut paused = task(8, false);
        paused.task.enabled = false;
        paused.task.unit = IntervalUnit::Minutes;
        paused.next_run = None;
        apply(Message::Snapshot(Ok(Snapshot {
            running: true,
            pid: Some(42),
            tasks: vec![running, paused],
        })));
        assert_eq!(
            view.get_scheduled_status().as_str(),
            "独立后台运行中 · PID 42"
        );
        {
            let rows = view.get_scheduled_rows();
            let first = rows.row_data(0).unwrap();
            let second = rows.row_data(1).unwrap();
            assert_eq!(first.id.as_str(), "7");
            assert_eq!(first.name.as_str(), "归档");
            assert_eq!(first.period.as_str(), "每 12 小时");
            assert_eq!(first.next_run.as_str(), "1970-01-01 00:00:01 UTC");
            assert!(first.enabled && first.running);
            assert_eq!(second.period.as_str(), "每 12 分钟");
            assert_eq!(second.next_run.as_str(), "—");
        }
        {
            let page = lock(&data);
            assert!(matches!(
                page.delete(7),
                Err("任务正在运行，请先停止本次执行")
            ));
            assert!(matches!(page.delete(8), Ok(Command::Delete(8))));
            assert!(matches!(page.delete(9), Ok(Command::Delete(9))));
            assert!(matches!(page.toggle(7), Ok(Command::Toggle(7, false))));
            assert!(matches!(page.toggle(8), Ok(Command::Toggle(8, true))));
            assert!(matches!(page.toggle(9), Err(TASK_NOT_FOUND)));
        }
        assert!(task_command(&view, &data, "7", |id| lock(&data).delete(id)).is_none());
        assert_eq!(
            view.get_scheduled_error().as_str(),
            "任务正在运行，请先停止本次执行"
        );
        let command = task_command(&view, &data, "8", |id| lock(&data).toggle(id));
        assert!(matches!(command, Some(Command::Toggle(8, true))));
        assert!(task_command(&view, &data, "无效", |_| panic!("无有效任务标识")).is_none());
        apply(Message::Snapshot(Err("库忙".into())));
        assert_eq!(view.get_scheduled_status().as_str(), "后台状态未知");
        assert!(view
            .get_scheduled_error()
            .as_str()
            .contains("先停止本次执行"));
        assert!(lock(&data).task(7).unwrap().running);

        apply(Message::Snapshot(Ok(Snapshot {
            running: true,
            pid: None,
            tasks: Vec::new(),
        })));
        assert!(view.get_scheduled_status().contains("正在启动"));
        assert!(lock(&data).task(7).is_err());
        apply(Message::Snapshot(Ok(Snapshot {
            running: false,
            pid: None,
            tasks: Vec::new(),
        })));
        assert_eq!(view.get_scheduled_status().as_str(), "独立后台未运行");
    }

    #[test]
    fn log_results_must_match_the_current_page_selection_and_revision() {
        let view = super::super::model_fixture::model();
        view.set_active_page(PageKey::ScheduledTasks);
        view.set_scheduled_log_open(true);
        view.set_scheduled_selected("7".into());
        view.set_scheduled_selected_run("10".into());
        let data = Mutex::new(PageData::default());
        let revision = AtomicU64::new(3);
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        let apply = |version, message| {
            apply_observation(&view, &data, &visible, &revision, version, message)
        };
        let log = run_log(10);
        assert!(!lock(&data).can_export("10"));

        apply(3, Message::History(7, Ok(vec![log.record.clone()])));
        assert_eq!(
            view.get_scheduled_runs()
                .row_data(0)
                .unwrap()
                .summary
                .as_str(),
            "1970-01-01 00:00:00 UTC · 手动 · 失败 · 输出已截断"
        );
        apply(3, Message::History(7, Err("加载历史失败".into())));
        assert_eq!(view.get_scheduled_error().as_str(), "加载历史失败");

        apply(2, Message::Log(10, Ok(log.clone())));
        apply(3, Message::Log(9, Ok(run_log(9))));
        view.set_active_page(PageKey::Organizer);
        apply(3, Message::Log(10, Ok(log.clone())));
        view.set_active_page(PageKey::ScheduledTasks);
        view.set_scheduled_log_open(false);
        apply(3, Message::History(7, Err("已关闭的面板不弹错".into())));
        apply(3, Message::Log(10, Ok(log.clone())));
        assert_eq!(view.get_scheduled_error().as_str(), "加载历史失败");
        assert!(view.get_scheduled_log_text().is_empty());
        assert!(!lock(&data).can_export("10"));

        view.set_scheduled_log_open(true);
        apply(3, Message::Log(10, Ok(log.clone())));
        {
            let text = view.get_scheduled_log_text();
            assert!(text.contains("退出码：7"));
            assert!(text.contains("耗时：50 毫秒"));
            assert!(text.contains("输出已截断，仅保留最新尾部。"));
            assert!(text.ends_with("退出"));
        }
        assert!(lock(&data).can_export("10"));
        assert!(!lock(&data).can_export("11"));
        assert!(!lock(&data).can_export(""));
        apply(3, Message::Log(10, Err("日志已移除".into())));
        assert!(!lock(&data).can_export("10"));
        assert_eq!(view.get_scheduled_log_text().as_str(), "日志读取失败");
        assert_eq!(view.get_scheduled_error().as_str(), "日志已移除");
        apply(3, Message::Log(10, Ok(log.clone())));
        assert_eq!(view.get_scheduled_error().as_str(), "加载历史失败");
        apply(3, Message::History(7, Ok(vec![log.record.clone()])));
        assert!(view.get_scheduled_error().is_empty());
        action_error(&view, &data, "保存失败".into());
        apply(3, Message::History(7, Err("读取失败".into())));
        apply(3, Message::History(7, Ok(vec![log.record.clone()])));
        assert_eq!(view.get_scheduled_error().as_str(), "保存失败");
        apply(3, Message::History(7, Ok(Vec::new())));
        assert!(!lock(&data).can_export("10"));
        assert!(view.get_scheduled_selected_run().is_empty());

        drop(active);
        apply(3, Message::Log(10, Ok(log)));
        assert!(!lock(&data).can_export("10"));
    }

    struct Source {
        list_result: Result<Snapshot, String>,
    }

    impl TaskSource for Source {
        fn list(&self) -> Result<Snapshot, String> {
            self.list_result.clone()
        }
        fn history(&self, id: i64) -> Result<Vec<RunRecord>, String> {
            let mut record = run_log(10).record;
            record.task_id = id;
            Ok(vec![record])
        }
        fn read_log(&self, id: i64) -> Result<RunLog, String> {
            Ok(run_log(id))
        }
    }

    #[test]
    fn observer_retries_failures_and_refreshes_only_live_output() {
        struct Logs(Cell<u32>);
        impl TaskSource for &Logs {
            fn list(&self) -> Result<Snapshot, String> {
                Ok(Snapshot {
                    running: true,
                    pid: Some(1),
                    tasks: Vec::new(),
                })
            }
            fn history(&self, _: i64) -> Result<Vec<RunRecord>, String> {
                Ok(vec![run_log(10).record])
            }
            fn read_log(&self, id: i64) -> Result<RunLog, String> {
                self.0.set(self.0.get() + 1);
                let mut log = run_log(id);
                match self.0.get() {
                    1 => return Err("暂时不可读".into()),
                    2 => {
                        log.record.status = "运行中".into();
                        log.record.ended_at = None;
                    }
                    _ => {}
                }
                Ok(log)
            }
        }
        let source = Logs(Cell::new(0));
        let active = Arc::new(());
        let request = Arc::new(Mutex::new(Request {
            selection: (Some(7), Some(10)),
            revision: 0,
        }));
        let mut ticks = 0..6;
        let mut rendered = 0;
        observe(
            &AtomicU64::new(0),
            &Arc::downgrade(&active),
            &Arc::downgrade(&request),
            || ticks.next().is_some(),
            || Ok(&source),
            |_, message| {
                if matches!(message, Message::Log(_, Ok(_))) {
                    rendered += 1;
                }
                true
            },
        );
        assert_eq!(source.0.get(), 3);
        assert_eq!(rendered, 2);
    }

    #[test]
    fn observer_reopens_failed_connection_and_ignores_changed_log_selection() {
        let revision = AtomicU64::new(0);
        let request = Arc::new(Mutex::new(Request {
            selection: (Some(7), Some(10)),
            revision: 0,
        }));
        let active = Arc::new(());
        let (wake, receiver) = mpsc::channel();
        for _ in 0..4 {
            wake.send(()).unwrap();
        }
        drop(wake);
        let mut opened = 0;
        let mut delivered = Vec::new();
        observe(
            &revision,
            &Arc::downgrade(&active),
            &Arc::downgrade(&request),
            || receiver.recv().is_ok(),
            || {
                opened += 1;
                match opened {
                    1 => Err("打不开".into()),
                    2 => Ok(Source {
                        list_result: Err("连接损坏".into()),
                    }),
                    3 => Ok(Source {
                        list_result: Ok(Snapshot {
                            running: false,
                            pid: None,
                            tasks: Vec::new(),
                        }),
                    }),
                    _ => panic!("可用连接不应重建"),
                }
            },
            |_, message| {
                match message {
                    Message::Snapshot(Err(error)) => delivered.push(error),
                    Message::Snapshot(Ok(_)) => {
                        if delivered.len() == 2 {
                            lock(&request).selection = (Some(8), Some(12));
                        }
                        delivered.push("状态".into());
                    }
                    Message::History(id, result) => {
                        delivered.push(format!("历史 {id}"));
                        assert_eq!(result.unwrap()[0].task_id, 8);
                    }
                    Message::Log(id, result) => {
                        delivered.push(format!("日志 {id}"));
                        assert_eq!(result.unwrap().record.id, 12);
                    }
                }
                true
            },
        );
        assert_eq!(
            delivered,
            ["打不开", "连接损坏", "状态", "状态", "历史 8", "日志 12"]
        );
    }

    #[test]
    fn observer_does_not_query_after_revision_changes_during_open() {
        let revision = AtomicU64::new(0);
        let visible = Arc::new(());
        let request = Arc::new(Mutex::new(Request {
            selection: (Some(7), Some(10)),
            revision: 0,
        }));
        let (wake, receiver) = mpsc::channel();
        wake.send(()).unwrap();
        wake.send(()).unwrap();
        drop(wake);
        observe(
            &revision,
            &Arc::downgrade(&visible),
            &Arc::downgrade(&request),
            || receiver.recv().is_ok(),
            || {
                revision.store(1, Ordering::Relaxed);
                Ok(Source {
                    list_result: Err("不应读库".into()),
                })
            },
            |_, _| panic!("操作使观察失效后不能再发布"),
        );
    }

    #[test]
    fn observer_stops_reading_on_rejected_publication_or_closed_page() {
        for rejected in ["open", "snapshot", "history", "log"] {
            let revision = AtomicU64::new(0);
            let request = Arc::new(Mutex::new(Request {
                selection: (Some(7), Some(10)),
                revision: 0,
            }));
            let active = Arc::new(());
            let (wake, receiver) = mpsc::channel();
            wake.send(()).unwrap();
            wake.send(()).unwrap();
            drop(wake);
            let mut sequence = Vec::new();
            observe(
                &revision,
                &Arc::downgrade(&active),
                &Arc::downgrade(&request),
                || receiver.recv().is_ok(),
                || {
                    if rejected == "open" {
                        return Err("暂时无法打开数据库".into());
                    }
                    Ok(Source {
                        list_result: Ok(Snapshot {
                            running: false,
                            pid: None,
                            tasks: Vec::new(),
                        }),
                    })
                },
                |_, message| {
                    let kind = match message {
                        Message::Snapshot(Ok(_)) => "snapshot",
                        Message::Snapshot(Err(_)) => "open",
                        Message::History(_, _) => "history",
                        Message::Log(_, _) => "log",
                    };
                    sequence.push(kind);
                    kind != rejected
                },
            );
            assert_eq!(sequence.last().copied(), Some(rejected));
            assert_eq!(
                sequence
                    .iter()
                    .filter(|&&kind| matches!(kind, "open" | "snapshot"))
                    .count(),
                1
            );
            assert_eq!(
                receiver.try_recv(),
                Ok(()),
                "窗口无法接收后停止消费后续刷新"
            );
        }

        let revision = AtomicU64::new(0);
        let (wake, receiver) = mpsc::channel();
        wake.send(()).unwrap();
        drop(wake);
        observe::<Source>(
            &revision,
            &Weak::new(),
            &Weak::new(),
            || receiver.recv().is_ok(),
            || panic!("离开页面后不打开后台库"),
            |_, _| panic!("离开页面后不发布结果"),
        );
    }

    #[test]
    fn exporting_writes_the_complete_log_and_reports_unwritable_destination() {
        let directory = PathBuf::from("定时任务工作目录");
        let text = log_text(&run_log(10));
        let path = directory.join("导出.txt");
        let (view, runtime, _observer) = controller();
        runtime
            .paths
            .accessible_directory
            .replace(Some(directory.clone()));
        view.set_scheduled_directory(directory.to_string_lossy().as_ref().into());
        view.invoke_scheduled_show_logs("7".into());
        view.invoke_scheduled_select_run("10".into());
        runtime.deliver(&view, 0, Message::Log(10, Ok(run_log(10))));
        view.invoke_scheduled_export_log();
        assert!(!view.get_scheduled_pending(), "取消导出不改变页面忙状态");
        assert_eq!(
            runtime.paths.export_start.borrow().as_deref(),
            Some(directory.as_path())
        );

        runtime.paths.export.replace(Some(path.clone()));
        view.invoke_scheduled_export_log();
        runtime.complete(&view);
        assert!(!view.get_scheduled_pending());
        assert!(view.get_scheduled_error().is_empty());
        assert_eq!(*runtime.actions.writes.borrow(), [(path, text.clone())]);

        runtime
            .actions
            .write_error
            .set(Some(std::io::ErrorKind::PermissionDenied));
        let missing_parent = directory.join("missing");
        let missing = missing_parent.join("导出.txt");
        view.set_scheduled_directory(missing_parent.to_string_lossy().as_ref().into());
        runtime.paths.export.replace(Some(missing.clone()));
        view.invoke_scheduled_export_log();
        assert!(
            runtime.paths.export_start.borrow().is_none(),
            "不存在的工作目录不可用作导出起点"
        );
        runtime.complete(&view);
        assert!(view
            .get_scheduled_error()
            .as_str()
            .starts_with("导出日志失败："));
        assert_eq!(
            runtime.actions.writes.borrow().len(),
            1,
            "目的地失败不能改写上次导出"
        );
        assert_eq!(
            view.get_scheduled_log_text().as_str(),
            text,
            "失败后仍可重选目的地"
        );
    }
}
