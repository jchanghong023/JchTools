//! 通用后台：接收原启动入口发来的模块激活请求。模块保留各自的业务互斥和停止规则。
use jchtools_cross_clipboard::{ReceiveStatus, Receiver};
use jchtools_file_server::Controller as FileServer;
use jchtools_foundation::app_exit::{self, ControlEndpoint};
use jchtools_foundation::app_exit::maintenance::{self, RecoveryModule, RecoveryPlan};
use jchtools_foundation::background_runtime::{self, HostMode, RuntimeMigration, Status, StatusBoard};
use jchtools_foundation::tool_catalog::{self, Activation, CapabilityKey as Key};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

pub(super) const TEMPORARY: u8 = 0;
pub(super) const MANUAL: u8 = 1;
pub(super) const AUTOSTART: u8 = 2;
pub(super) const RETIRING: u8 = 3;

pub(super) type Maintenance = Arc<Mutex<Option<mpsc::Sender<super::Command>>>>;

pub(super) fn listen(mode: Arc<AtomicU8>, maintenance: Maintenance) -> Result<(), String> {
    let listener = ControlEndpoint::Background
        .claim()?
        .ok_or("统一后台控制已由其他进程占用")?;
    app_exit::host_modules();
    let board = background_runtime::host().ok_or("后台状态未建立")?;
    listener.start_with(move || {
        let mut modules = Modules::new(Workers {
            context: (),
            scheduled: |_| jchtools_scheduled_tasks::serve(),
            pressure: |_| jchtools_system_pressure::serve(),
            codeagent: |_| jchtools_codeagent::codeagent::serve(),
            meeting: |_, task| jchtools_meeting_booking::activate(task),
            recover_meeting: |_| jchtools_meeting_booking::recover(),
            center: |_| jchtools_codeagent::sharing::start_center_if_local(),
        });
        let host = NativeModules(RefCell::new(FileServer::new()));
        if board.mode().resident() {
            host.start_file_server();
            modules.recover_meeting();
        }
        move |request: String| {
            ModuleControl { mode: &mode, maintenance: &maintenance, board, host: &host }
                .dispatch(&request, || Ok(app_exit::paused() || app_exit::exiting()?), &mut modules)
        }
    })
}

#[derive(Clone)]
struct Workers<C> {
    context: C,
    scheduled: fn(&C) -> Result<(), String>,
    pressure: fn(&C) -> Result<(), String>,
    codeagent: fn(&C) -> Result<(), String>,
    meeting: fn(&C, &str) -> Result<(), String>,
    recover_meeting: fn(&C) -> Result<(), String>,
    center: fn(&C),
}

impl<C> Workers<C> {
    fn run(&self, role: Role) -> Result<(), String> {
        match role {
            Role::Scheduled => (self.scheduled)(&self.context),
            Role::Pressure => (self.pressure)(&self.context),
            Role::Codeagent => (self.codeagent)(&self.context),
            Role::Meeting => (self.recover_meeting)(&self.context),
            Role::Center => {
                (self.center)(&self.context);
                Ok(())
            }
        }
    }
}

struct Modules<C> {
    workers: Workers<C>,
    clipboard: Option<Receiver>,
    welink: Option<jchtools_welink_forwarding::Controller>,
    red_clipboard: Option<jchtools_red_zone_clipboard::Controller>,
    foreground_activated: bool,
    meeting_recovered: bool,
    migration: Option<Arc<Mutex<RuntimeMigration>>>,
    center: Option<std::thread::JoinHandle<()>>,
    scheduled: Option<std::thread::JoinHandle<()>>,
    codeagent: Option<std::thread::JoinHandle<()>>,
}

impl<C> Modules<C> {
    fn new(workers: Workers<C>) -> Self {
        Self {
            workers,
            clipboard: None,
            welink: None,
            red_clipboard: None,
            foreground_activated: false,
            meeting_recovered: false,
            migration: None,
            center: None,
            scheduled: None,
            codeagent: None,
        }
    }
}

impl<C: Clone + Send + 'static> Modules<C> {
    fn recover_meeting(&mut self) {
        if self.meeting_recovered {
            return;
        }
        let workers = self.workers.clone();
        match launch_module(Role::Meeting, move || workers.run(Role::Meeting)) {
            Ok(_) => self.meeting_recovered = true,
            Err(error) => tracing::warn!(event = "meeting_recovery_not_started", reason = %jchtools_foundation::logging::safe_error(&error)),
        }
    }
}

trait ModuleHost {
    fn start_file_server(&self);
    fn file_server_status(&self) -> String;
    fn apply_file_server(&self, id: &str) -> Result<(), String>;
    fn verify_stop(&self, path: &Path) -> Result<(), String>;
    fn take_recovery(&self, path: &Path) -> Result<RecoveryPlan, String>;
    fn start_clipboard(&self) -> Result<Option<Receiver>, String>;
    fn migrate_runtime(&self, state: &Arc<Mutex<RuntimeMigration>>) -> Result<(), String>;
    fn now(&self) -> Instant;
    fn wait(&self, duration: Duration);
}

struct NativeModules(RefCell<FileServer>);

impl ModuleHost for NativeModules {
    fn start_file_server(&self) { self.0.borrow_mut().resident(); }

    fn file_server_status(&self) -> String { self.0.borrow().status() }

    fn apply_file_server(&self, id: &str) -> Result<(), String> { self.0.borrow_mut().apply(id) }

    fn verify_stop(&self, path: &Path) -> Result<(), String> {
        maintenance::verify_stop(path)
    }

    fn take_recovery(&self, path: &Path) -> Result<RecoveryPlan, String> {
        maintenance::take_recovery(path)
    }

    fn start_clipboard(&self) -> Result<Option<Receiver>, String> {
        Receiver::start(jchtools_foundation::app_paths::state_dir()?).map(Some)
    }

    fn migrate_runtime(&self, state: &Arc<Mutex<RuntimeMigration>>) -> Result<(), String> {
        let state = state.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let lifetime = app_exit::listen_named_module("共享运行目录迁移", {
            let cancel = cancel.clone();
            move |phase| match phase {
                app_exit::Phase::Prepare => Ok(vec!["正在迁移共享运行目录".into()]),
                app_exit::Phase::Cancel => Ok(Vec::new()),
                app_exit::Phase::Stop => {
                    cancel.store(true, Ordering::Release);
                    // 线程持有 lifetime 直到迁移结束，退出协调器据此等待收尾。
                    Ok(Vec::new())
                }
            }
        })?;
        std::thread::Builder::new().name("runtime-migration".into()).spawn(move || {
            let result = jchtools_foundation::xberg_settings::initialize().and_then(|()| {
                jchtools_assets::runtime_assets::migrate_bundled_runtime(&cancel, |message| {
                    if let Ok(mut status) = state.lock() {
                        status.progress = Some(message);
                    }
                }).map(drop)
            });
            if let Err(error) = &result {
                tracing::warn!(event = "runtime_migration_failed", reason = %jchtools_foundation::logging::safe_error(error));
            }
            if let Ok(mut status) = state.lock() {
                status.finished = true;
                status.error = result.err();
            }
            drop(lifetime);
        }).map(drop).map_err(|error| error.to_string())
    }

    fn now(&self) -> Instant { Instant::now() }

    fn wait(&self, duration: Duration) { std::thread::sleep(duration); }
}

struct ModuleControl<'a, H> {
    mode: &'a AtomicU8,
    maintenance: &'a Maintenance,
    board: &'a StatusBoard,
    host: &'a H,
}

impl<H: ModuleHost> ModuleControl<'_, H> {
    fn dispatch(
        &self,
        request: &str,
        shutting_down: impl FnOnce() -> Result<bool, String>,
        modules: &mut Modules<impl Clone + Send + 'static>,
    ) -> Result<String, String> {
        match route(self.mode, request, shutting_down)? {
            Route::Status(previous) => {
                if let Some(controller) = modules.welink.as_mut() {
                    controller.refresh_overview();
                }
                self.board.reply(previous)
            }
            Route::MigrationStatus => {
                if let Some(status) = &modules.migration {
                    serde_json::to_string(&*status.lock().map_err(|_| "共享运行目录迁移状态不可读")?)
                } else {
                    serde_json::to_string(&RuntimeMigration::default())
                }.map_err(|error| error.to_string())
            }
            Route::Retiring => Ok(background_runtime::RETIRING_REPLY.into()),
            Route::FileServerStatus => Ok(file_server_reply(self.host.file_server_status())),
            Route::FileServerApply(id) => self.host.apply_file_server(id)
                .map(|()| String::new())
                .map_err(file_server_reply),
            Route::MaintenanceHandoff(path) => {
                let path = PathBuf::from(path);
                self.host.verify_stop(&path)?;
                request_maintenance(self.maintenance, path, Duration::from_secs(35))
            }
            Route::Promoted => {
                self.publish_resident_mode();
                self.host.start_file_server();
                modules.recover_meeting();
                Ok(String::new())
            }
            Route::Activate => {
                self.publish_resident_mode();
                self.host.start_file_server();
                modules.recover_meeting();
                self.attach_runtime(modules);
                self.activate_modules(modules);
                Ok(String::new())
            }
            Route::Recover(path) => {
                let plan = self.host.take_recovery(Path::new(path))?;
                if plan.autostart {
                    self.mode.store(AUTOSTART, Ordering::Release);
                    self.publish_resident_mode();
                }
                self.recover_modules(modules, plan)
            }
            Route::Clipboard(action) => self.clipboard(&mut modules.clipboard, action),
            Route::Welink(action) => {
                let result = modules.welink
                    .get_or_insert_with(jchtools_welink_forwarding::Controller::default)
                    .command(action);
                if action != "status" && result.is_err() {
                    self.board.update(Key::WeLinkForwarding, Status::Failed, Some("WeLink 后台操作失败"));
                }
                result
            }
            Route::RedClipboard(action) => {
                let result = modules.red_clipboard
                    .get_or_insert_with(jchtools_red_zone_clipboard::Controller::default)
                    .command(action);
                if action != "status" && result.is_err() {
                    self.board.update(Key::RedZoneClipboard, Status::Failed, Some("红区后台操作失败"));
                }
                result
            }
            Route::Service(role, arg) => start_role(modules, role, arg).map(|()| String::new()),
        }
    }

    fn clipboard(&self, clipboard: &mut Option<Receiver>, action: &str) -> Result<String, String> {
        if action.is_empty() {
            // 先保存接收器再等待配置回执。超时不代表线程已停止，重试仍须复用它。
            self.attach_clipboard(clipboard)?;
        }
        clipboard_command(clipboard, action, self.board, || Ok(None))
    }

    fn publish_resident_mode(&self) {
        self.board.update_mode(if self.mode.load(Ordering::Acquire) == AUTOSTART {
            HostMode::Login
        } else {
            HostMode::Manual
        });
    }
}

fn start_role<C: Clone + Send + 'static>(
    modules: &mut Modules<C>,
    role: Role,
    argument: &str,
) -> Result<(), String> {
    if role == Role::Meeting {
        return (modules.workers.meeting)(&modules.workers.context, argument)
            .inspect_err(|error| tracing::warn!(event = "meeting_activation_refused", reason = %jchtools_foundation::logging::safe_error(error)));
    }
    let running = match role {
        Role::Scheduled => Some(&mut modules.scheduled),
        Role::Codeagent => Some(&mut modules.codeagent),
        Role::Center => Some(&mut modules.center),
        _ => None,
    };
    if running.as_ref().is_some_and(|slot| slot.as_ref().is_some_and(|worker| !worker.is_finished())) {
        return Ok(());
    }
    let workers = modules.workers.clone();
    let worker = launch_module(role, move || workers.run(role))
        .inspect_err(|_| {
            background_runtime::publish(role.key(), Status::Failed, Some("无法启动后台能力"));
        })?;
    if let Some(slot) = running {
        *slot = Some(worker);
    }
    Ok(())
}

fn initial_actions(
    activated: &mut bool,
    mut launch: impl FnMut(Key) -> Result<(), String>,
) -> Result<(), String> {
    let first = !std::mem::replace(activated, true);
    collect_actions(
        tool_catalog::capabilities().iter()
            .filter(|item| item.activation == Activation::Foreground)
            .filter(|item| first || matches!(item.key, Key::ScheduledTasks | Key::CrossClipboardReceive | Key::CodeAgentCenter))
            .map(|item| item.key),
        &mut launch,
    )
}

fn collect_actions(
    keys: impl IntoIterator<Item = Key>,
    mut launch: impl FnMut(Key) -> Result<(), String>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for key in keys {
        if let Err(error) = launch(key) {
            tracing::warn!(capability = key.as_str(), reason = %jchtools_foundation::logging::safe_error(&error), "后台能力激活失败");
            failures.push(key.descriptor().name);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("后台能力尚未恢复：{}", failures.join("、")))
    }
}

impl<H: ModuleHost> ModuleControl<'_, H> {
    fn attach_runtime(&self, modules: &mut Modules<impl Clone + Send + 'static>) {
        if modules.migration.as_ref().is_some_and(|state| {
            state.lock().is_ok_and(|status| !status.finished || status.error.is_none())
        }) {
            return;
        }
        let state = Arc::new(Mutex::new(RuntimeMigration::default()));
        if let Err(error) = self.host.migrate_runtime(&state) {
            tracing::warn!(event = "runtime_migration_not_started", reason = %jchtools_foundation::logging::safe_error(&error));
            if let Ok(mut status) = state.lock() {
                status.finished = true;
                status.error = Some(error);
            }
        }
        modules.migration = Some(state);
    }

    fn activate_modules(&self, modules: &mut Modules<impl Clone + Send + 'static>) {
        let first = !modules.foreground_activated;
        let mut activated = modules.foreground_activated;
        let result = initial_actions(&mut activated, |key| match key {
            Key::ScheduledTasks => start_role(modules, Role::Scheduled, ""),
            Key::CrossClipboardReceive => clipboard_command(&mut modules.clipboard, "", self.board, || self.host.start_clipboard()).map(drop),
            Key::CodeAgentToken => start_role(modules, Role::Codeagent, ""),
            Key::CodeAgentCenter => start_role(modules, Role::Center, ""),
            _ => unreachable!("非首屏能力"),
        });
        modules.foreground_activated = activated;
        if first {
            tracing::info!(event = "background_foreground_activation", ok = result.is_ok(), "首屏后台能力已提交");
        }
    }

    fn attach_clipboard(&self, clipboard: &mut Option<Receiver>) -> Result<(), String> {
        if clipboard.is_none() {
            clipboard_command(clipboard, "", self.board, || self.host.start_clipboard())?;
        }
        Ok(())
    }

    fn recover_modules(
        &self,
        modules: &mut Modules<impl Clone + Send + 'static>,
        plan: RecoveryPlan,
    ) -> Result<String, String> {
        let keys = plan.modules.into_iter().map(|module| match module {
            RecoveryModule::ScheduledTasks => Key::ScheduledTasks,
            RecoveryModule::CodeAgent => Key::CodeAgentToken,
            RecoveryModule::Clipboard => Key::CrossClipboardReceive,
        });
        let mut waiting = Vec::new();
        let launched = collect_actions(keys, |key| {
            match key {
                Key::ScheduledTasks => start_role(modules, Role::Scheduled, ""),
                Key::CodeAgentToken => start_role(modules, Role::Codeagent, ""),
                Key::CrossClipboardReceive => self.attach_clipboard(&mut modules.clipboard),
                _ => unreachable!("不可恢复的能力"),
            }?;
            waiting.push(key);
            Ok(())
        });
        let deadline = self.host.now() + Duration::from_secs(5);
        let restored = collect_actions(waiting, |key| {
            wait_for_attachment(
                key,
                || self.board.capability(key),
                || self.host.now() < deadline,
                || self.host.wait(Duration::from_millis(20)),
            )
        });
        match (launched, restored) {
            (Ok(()), Ok(())) => Ok(String::new()),
            (Err(reason), Ok(())) | (Ok(()), Err(reason)) => Err(reason),
            (Err(launch), Err(restore)) => Err(format!("{launch}；{restore}")),
        }
    }
}

fn wait_for_attachment(
    key: Key,
    mut capability: impl FnMut() -> Option<(bool, Status)>,
    mut time_left: impl FnMut() -> bool,
    mut wait: impl FnMut(),
) -> Result<(), String> {
    loop {
        match capability() {
            Some((true, _)) => return Ok(()),
            Some((false, Status::Disabled)) if key == Key::CrossClipboardReceive => return Ok(()),
            Some((false, Status::Failed | Status::Unknown)) | None => return Err("未取得原后台能力的业务所有权".into()),
            _ if time_left() => wait(),
            _ => return Err("未确认后台能力已恢复".into()),
        }
    }
}

pub(super) fn recovery_plan() -> Result<RecoveryPlan, String> {
    let host = background_runtime::host().ok_or("无法确认后台运行事实")?;
    plan_for(host.snapshot(), || host.attached_capabilities())
}

fn plan_for(
    snapshot: background_runtime::StatusSnapshot,
    attached: impl FnOnce() -> Vec<Key>,
) -> Result<RecoveryPlan, String> {
    if snapshot.mode == HostMode::Retiring {
        return Err("临时推理仍在收尾，请稍后维护".into());
    }
    let mut modules = Vec::new();
    for item in snapshot.capabilities {
        if item.status == Status::Starting {
            return Err("仍有后台能力正在启动，请稍后维护".into());
        }
    }
    for key in attached() {
        match key {
            Key::ScheduledTasks => modules.push(RecoveryModule::ScheduledTasks),
            Key::CodeAgentToken => modules.push(RecoveryModule::CodeAgent),
            Key::CrossClipboardReceive => modules.push(RecoveryModule::Clipboard),
            _ => {}
        }
    }
    Ok(RecoveryPlan {
        resident: snapshot.mode.resident(),
        autostart: snapshot.mode == HostMode::Login,
        modules,
    })
}

fn launch_module(
    role: Role,
    worker: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, String> {
    let key = role.key();
    let role = key.as_str();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    std::thread::Builder::new()
        .name(role.into())
        .spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _entered = span.enter();
                if let Err(error) = worker() {
                    background_runtime::publish(key, Status::Failed, Some("后台模块未能正常完成"));
                    tracing::error!(module = role, reason = %jchtools_foundation::logging::safe_error(&error), "统一后台模块停止异常");
                }
            });
        })
        .map_err(|error| format!("无法启动后台模块：{error}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Scheduled,
    Pressure,
    Codeagent,
    Meeting,
    Center,
}

impl Role {
    fn key(self) -> Key {
        match self {
            Self::Scheduled => Key::ScheduledTasks,
            Self::Pressure => Key::SystemPressure,
            Self::Codeagent => Key::CodeAgentToken,
            Self::Meeting => Key::MeetingBooking,
            Self::Center => Key::CodeAgentCenter,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Status(&'a str),
    MigrationStatus,
    Retiring,
    FileServerStatus,
    FileServerApply(&'a str),
    MaintenanceHandoff(&'a str),
    Promoted,
    Activate,
    Recover(&'a str),
    Clipboard(&'a str),
    Welink(&'a str),
    RedClipboard(&'a str),
    Service(Role, &'a str),
}

fn route<'a>(
    mode: &AtomicU8,
    request: &'a str,
    shutting_down: impl FnOnce() -> Result<bool, String>,
) -> Result<Route<'a>, String> {
    if request == background_runtime::RUNTIME_MIGRATION_REQUEST {
        return Ok(Route::MigrationStatus);
    }
    if request == background_runtime::STATUS_REQUEST {
        return Ok(Route::Status(""));
    }
    if let Some(previous) = request.strip_prefix(background_runtime::STATUS_REQUEST)
        .and_then(|suffix| suffix.strip_prefix(':'))
    {
        return Ok(Route::Status(previous));
    }
    if request == background_runtime::FILE_SERVER_STATUS_REQUEST {
        return Ok(Route::FileServerStatus);
    }
    if let Some(path) = request.strip_prefix("maintenance-stop:") {
        return Ok(Route::MaintenanceHandoff(path));
    }
    if shutting_down()? {
        return Err("秒启工具箱正在退出".into());
    }
    let next = match request {
        background_runtime::LOGIN_REQUEST => Some(AUTOSTART),
        background_runtime::RESIDENT_REQUEST | background_runtime::ACTIVATE_REQUEST => Some(MANUAL),
        _ => None,
    };
    if let Some(next) = next {
        return match mode.compare_exchange(TEMPORARY, next, Ordering::AcqRel, Ordering::Acquire) {
            Err(RETIRING) if request != background_runtime::RESIDENT_REQUEST => Ok(Route::Retiring),
            Err(RETIRING) => Err("临时推理后台正在退出，请稍后重试".into()),
            _ if request == background_runtime::ACTIVATE_REQUEST => Ok(Route::Activate),
            _ => Ok(Route::Promoted),
        };
    }
    if matches!(mode.load(Ordering::Acquire), TEMPORARY | RETIRING) {
        return Err("当前后台仅为独立命令行提供推理".into());
    }
    if let Some(path) = request.strip_prefix("recover:") {
        return Ok(Route::Recover(path));
    }
    if let Some(id) = request.strip_prefix(background_runtime::FILE_SERVER_APPLY_PREFIX) {
        return Ok(Route::FileServerApply(id));
    }
    let (module, argument) = request.split_once(':').unwrap_or((request, ""));
    let capability = match module {
        "clipboard" => Some(Key::CrossClipboardReceive),
        "codeagent" => Some(Key::CodeAgentToken),
        "meeting" => Some(Key::MeetingBooking),
        id => Key::from_id(id),
    };
    Ok(match (capability, argument.is_empty()) {
        (Some(Key::CrossClipboardReceive), _) => Route::Clipboard(argument),
        (Some(Key::WeLinkForwarding), _) => Route::Welink(argument),
        (Some(Key::RedZoneClipboard), _) => Route::RedClipboard(argument),
        (Some(Key::ScheduledTasks), true) => Route::Service(Role::Scheduled, argument),
        (Some(Key::SystemPressure), true) => Route::Service(Role::Pressure, argument),
        (Some(Key::CodeAgentToken), true) => Route::Service(Role::Codeagent, argument),
        (Some(Key::MeetingBooking), false) if argument.len() == 36 => Route::Service(Role::Meeting, argument),
        _ => return Err("不支持此后台模块请求".into()),
    })
}

fn file_server_reply(mut text: String) -> String {
    // The local control reply is a single line; keep the actionable opening even for long paths.
    const MAX_DETAIL_BYTES: usize = 4000;
    if text.len() > MAX_DETAIL_BYTES {
        let end = text.floor_char_boundary(MAX_DETAIL_BYTES - '…'.len_utf8());
        text.truncate(end);
        text.push('…');
    }
    if text.contains(['\r', '\n']) {
        text = text.replace(['\r', '\n'], " ");
    }
    text
}

fn request_maintenance(
    maintenance: &Maintenance,
    path: std::path::PathBuf,
    timeout: Duration,
) -> Result<String, String> {
    let sender = maintenance
        .lock()
        .map_err(|_| "后台维护入口状态异常")?
        .clone()
        .ok_or("独立 OCR 正在运行，请稍后维护")?;
    let (reply, waiting) = mpsc::sync_channel(1);
    sender
        .send(super::Command::MaintenanceHandoff(path, reply))
        .map_err(|_| "后台正在退出")?;
    waiting
        .recv_timeout(timeout)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => "等待后台维护答复超时",
            mpsc::RecvTimeoutError::Disconnected => "后台维护回执通道已关闭",
        })?
        .map(|()| String::new())
}

pub(super) fn clipboard_command(
    clipboard: &mut Option<Receiver>,
    action: &str,
    board: &StatusBoard,
    start: impl FnOnce() -> Result<Option<Receiver>, String>,
) -> Result<String, String> {
    let result = clipboard_command_with(clipboard, action, start);
    if action.is_empty() {
        match &result {
            Ok(_) if clipboard.is_none() => board.update(Key::CrossClipboardReceive, Status::Disabled, Some("未配置接收仓库")),
            Err(_) => board.update(Key::CrossClipboardReceive, Status::Failed, Some("无法启动或重载接收")),
            Ok(_) => {}
        }
    }
    result
}

trait ClipboardReceiver {
    fn reload(&mut self) -> Result<(), String>;
    fn status(&self) -> ReceiveStatus;
    fn log(&self, id: &str) -> Result<Arc<str>, String>;
    fn copy(&self, id: &str) -> Result<(), String>;
}

impl ClipboardReceiver for Receiver {
    fn reload(&mut self) -> Result<(), String> {
        Receiver::reload(self)
    }

    fn status(&self) -> ReceiveStatus {
        Receiver::status(self)
    }

    fn log(&self, id: &str) -> Result<Arc<str>, String> {
        Receiver::log(self, id)
    }

    fn copy(&self, id: &str) -> Result<(), String> {
        Receiver::copy(self, id)
    }
}

fn clipboard_command_with<R: ClipboardReceiver>(
    clipboard: &mut Option<R>,
    action: &str,
    start: impl FnOnce() -> Result<Option<R>, String>,
) -> Result<String, String> {
    if action.is_empty() {
        if let Some(receiver) = clipboard {
            receiver.reload()?;
        } else {
            *clipboard = start()?;
        }
        return Ok(String::new());
    }
    if action == "attached" {
        return Ok(clipboard.is_some().to_string());
    }
    if action == "status" {
        let mut status = clipboard
            .as_ref()
            .map_or_else(ReceiveStatus::default, ClipboardReceiver::status);
        status.error = status.error.chars().take(400).collect();
        return serde_json::to_string(&status).map_err(|error| error.to_string());
    }
    let receiver = clipboard.as_ref().ok_or("剪贴板接收未开启")?;
    let (verb, id) = action.split_once(':').ok_or("剪贴板请求无效")?;
    match verb {
        "log" => {
            // 留出控制帧成功标记、分块标记和换行；偏移量按 UTF-8 字节计。
            const CHUNK: usize = 4096 - 3;
            let (id, offset) = match id.rsplit_once('@') {
                Some((id, offset)) => (id, offset.parse::<usize>().map_err(|_| "日志偏移无效")?),
                None => (id, 0),
            };
            let json = receiver.log(id)?;
            let tail = json.get(offset..).filter(|s| !s.is_empty()).ok_or("日志偏移无效")?;
            if tail.len() > CHUNK {
                Ok(format!("+{}", &tail[..tail.floor_char_boundary(CHUNK)]))
            } else if offset == 0 {
                Ok(tail.to_owned())
            } else {
                Ok(format!("={tail}"))
            }
        }
        "copy" => receiver.copy(id).map(|()| String::new()),
        _ => Err("剪贴板操作不受支持".into()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use jchtools_cross_clipboard::ReceiveLog;
    use serde_json::Value;
    use std::cell::Cell;

    #[test]
    fn file_server_observation_only_reports_and_apply_respects_residency_and_shutdown() {
        use background_runtime::{FILE_SERVER_APPLY_PREFIX, FILE_SERVER_STATUS_REQUEST};

        for (promote, expected_mode) in [
            (background_runtime::LOGIN_REQUEST, HostMode::Login),
            (background_runtime::RESIDENT_REQUEST, HostMode::Manual),
        ] {
            let mode = AtomicU8::new(TEMPORARY);
            let board = StatusBoard::new("file-server".into(), HostMode::Temporary);
            let maintenance = Maintenance::default();
            let host = IsolatedHost::new(Err("不应读取状态目录".into()));
            let control = ModuleControl { mode: &mode, maintenance: &maintenance, board: &board, host: &host };
            let (mut modules, started, _) = isolated_modules();
            let observe = |modules: &mut Modules<Arc<ModuleWork>>| {
                control.dispatch(FILE_SERVER_STATUS_REQUEST, || panic!("观察不能调用退出检查"), modules)
            };
            let apply = format!("{FILE_SERVER_APPLY_PREFIX}stage_202");
            assert_eq!(observe(&mut modules), Ok("等待后台常驻".into()));
            assert_eq!(board.mode(), HostMode::Temporary);
            assert!(control.dispatch(&apply, || Ok(false), &mut modules).unwrap_err().contains("独立命令行"));
            assert!(host.applied_file_server_ids.borrow().is_empty());

            control.dispatch(promote, || Ok(false), &mut modules).unwrap();
            assert_eq!(board.mode(), expected_mode);
            assert_eq!(observe(&mut modules), Ok("监听中：端口 47863".into()));
            assert!(control.dispatch(&apply, || Ok(true), &mut modules).unwrap_err().contains("正在退出"));
            assert_eq!(observe(&mut modules), Ok("监听中：端口 47863".into()));
            assert!(host.applied_file_server_ids.borrow().is_empty());

            // Releasing the exit gate after cancellation must not replay the refused save.
            assert_eq!(observe(&mut modules), Ok("监听中：端口 47863".into()));
            assert!(host.applied_file_server_ids.borrow().is_empty());
            assert_eq!(control.dispatch(&apply, || Ok(false), &mut modules), Ok(String::new()));
            host.file_server_apply_error.set(Some("配置修订已过期，\r\n请刷新。"));
            assert_eq!(control.dispatch("file-server:apply:stage_201", || Ok(false), &mut modules),
                Err("配置修订已过期，  请刷新。".into()));
            assert_eq!(observe(&mut modules), Ok("监听中：端口 47863".into()));
            assert_eq!(&*host.applied_file_server_ids.borrow(), &["stage_202", "stage_201"]);
            assert_eq!(host.root_reads.get(), 0);
            assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn file_server_replies_fit_control_frames_without_splitting_utf8() {
        let output = file_server_reply(format!("端口 47863 不可用，请修改端口。\n{}", "文件".repeat(900)));
        assert!(output.starts_with("端口 47863 不可用，请修改端口。 文件"));
        assert!(output.ends_with('…'));
        assert!(output.len() < 4095);
        assert!(!output.contains('\n'));
    }

    #[test]
    fn recovery_requires_actual_attachment_and_respects_changed_clipboard_configuration() {
        let states = RefCell::new([Some((false, Status::Starting)), Some((true, Status::Disabled))].into_iter());
        let waited = Cell::new(false);
        assert_eq!(wait_for_attachment(Key::CodeAgentToken, || states.borrow_mut().next().unwrap(), || true, || waited.set(true)), Ok(()));
        assert!(waited.get());
        assert!(wait_for_attachment(Key::ScheduledTasks, || Some((false, Status::Ready)), || false, || panic!("已到期")).is_err());
        assert!(wait_for_attachment(Key::ScheduledTasks, || Some((false, Status::Unknown)), || panic!("其他会话占用"), || panic!("其他会话占用")).is_err());
        assert_eq!(wait_for_attachment(Key::CrossClipboardReceive, || Some((false, Status::Disabled)), || false, || panic!("已关闭就不恢复")), Ok(()));
    }

    #[test]
    fn login_and_status_are_not_first_frame_and_reopening_never_repeats_initial_work() {
        let mode = AtomicU8::new(TEMPORARY);
        assert_eq!(route(&mode, "status-v2:old:9", || panic!("只读状态不触发退出检查")), Ok(Route::Status("old:9")));
        assert_eq!(route(&mode, background_runtime::LOGIN_REQUEST, || Ok(false)), Ok(Route::Promoted));
        assert_eq!(mode.load(Ordering::Acquire), AUTOSTART);
        assert_eq!(route(&mode, background_runtime::ACTIVATE_REQUEST, || Ok(false)), Ok(Route::Activate));
        let mut activated = false;
        let mut ran = Vec::new();
        let result = initial_actions(&mut activated, |key| {
            ran.push(key);
            if key == Key::CrossClipboardReceive { Err("接收不可用".into()) } else { Ok(()) }
        });
        assert!(result.unwrap_err().contains(Key::CrossClipboardReceive.descriptor().name));
        initial_actions(&mut activated, |key| {
            ran.push(key);
            Ok(())
        }).unwrap();
        assert_eq!(ran, [
            Key::ScheduledTasks, Key::CrossClipboardReceive, Key::CodeAgentToken, Key::CodeAgentCenter,
            Key::ScheduledTasks, Key::CrossClipboardReceive, Key::CodeAgentCenter,
        ]);
        assert_eq!(mode.load(Ordering::Acquire), AUTOSTART);
    }

    #[test]
    fn live_status_is_read_only_and_one_foreground_activation_starts_only_its_own_modules() {
        let dir = tempfile::tempdir().unwrap();
        let mode = AtomicU8::new(TEMPORARY);
        let board = StatusBoard::new("first-session".into(), HostMode::Temporary);
        let maintenance = Maintenance::default();
        let host = IsolatedHost::new(Ok(dir.path().to_owned()));
        let control = ModuleControl { mode: &mode, maintenance: &maintenance, board: &board, host: &host };
        let (mut modules, started, release) = isolated_modules();
        let view = |modules: &mut Modules<Arc<ModuleWork>>, request| {
            let raw = control.dispatch(request, || panic!("查看状态不得检查退出或唤醒业务"), modules).unwrap();
            serde_json::from_str::<background_runtime::StatusSnapshot>(&raw).unwrap()
        };
        let initial = view(&mut modules, background_runtime::STATUS_REQUEST);
        assert_eq!(initial.mode, HostMode::Temporary);
        let migration = |modules: &mut Modules<Arc<ModuleWork>>| {
            let json = control.dispatch(background_runtime::RUNTIME_MIGRATION_REQUEST, || panic!("迁移查询只读"), modules).unwrap();
            serde_json::from_str::<background_runtime::RuntimeMigration>(&json).unwrap()
        };
        assert!(!migration(&mut modules).finished);
        assert_eq!(host.root_reads.get(), 0);
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));

        control.dispatch(background_runtime::LOGIN_REQUEST, || Ok(false), &mut modules).unwrap();
        let login = view(&mut modules, "status-v2:old-session:0");
        assert_eq!(login.mode, HostMode::Login);
        assert_eq!(login.version.generation, initial.version.generation);
        assert_ne!(login.version.revision, initial.version.revision);
        assert_eq!(host.root_reads.get(), 0);
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));

        control.dispatch(background_runtime::ACTIVATE_REQUEST, || Ok(false), &mut modules).unwrap();
        assert!(migration(&mut modules).finished);
        assert_eq!(host.migrations.get(), 1);
        let mut keys = [started.recv_timeout(Duration::from_secs(2)).unwrap(),
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            started.recv_timeout(Duration::from_secs(2)).unwrap()];
        keys.sort_unstable_by_key(|key| key.as_str());
        assert_eq!(keys, [Key::CodeAgentCenter, Key::CodeAgentToken, Key::ScheduledTasks]);
        modules.codeagent.take().unwrap().join().unwrap();
        modules.center.take().unwrap().join().unwrap();

        control.dispatch(background_runtime::ACTIVATE_REQUEST, || Ok(false), &mut modules).unwrap();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), Key::CodeAgentCenter);
        control.dispatch(Key::ScheduledTasks.as_str(), || Ok(false), &mut modules).unwrap();
        assert!(modules.codeagent.is_none(), "重开不会重新提交已激活的凭据维护");
        assert_eq!(host.migrations.get(), 1, "已完成的随包迁移不会重复提交");
        assert_eq!(host.root_reads.get(), 2, "上次未附接接收器，重开应检查最新配置");
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let live = view(&mut modules, background_runtime::STATUS_REQUEST);
        assert!(live.capabilities.iter().any(|item| item.capability == Key::CrossClipboardReceive && item.status == Status::Disabled));
        let previous = format!("status-v2:{}:{}", live.version.generation, live.version.revision);
        assert_eq!(control.dispatch(&previous, || panic!("条件查询不接单"), &mut modules), Ok(String::new()));

        control.dispatch(Key::SystemPressure.as_str(), || Ok(false), &mut modules).unwrap();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), Key::SystemPressure);
        release.send(()).unwrap();
        modules.scheduled.take().unwrap().join().unwrap();
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn recovery_uses_validated_plan_once_and_reports_launch_and_attachment_failures() {
        let mode = AtomicU8::new(MANUAL);
        let board = StatusBoard::new("restarted".into(), HostMode::Manual);
        let maintenance = Maintenance::default();
        let host = IsolatedHost::new(Err("接收配置仍未迁移".into()));
        host.recovery.replace(Some(RecoveryPlan {
            resident: true,
            autostart: true,
            modules: vec![RecoveryModule::CodeAgent, RecoveryModule::Clipboard, RecoveryModule::ScheduledTasks],
        }));
        let control = ModuleControl { mode: &mode, maintenance: &maintenance, board: &board, host: &host };
        let (mut modules, started, release) = isolated_modules();
        let refused = control.dispatch("maintenance-stop:foreign", || panic!("先核验凭据"), &mut modules);
        assert_eq!(refused, Err("维护方不匹配".into()));
        assert_eq!(control.dispatch("maintenance-stop:owned", || Ok(true), &mut modules),
            Err("独立 OCR 正在运行，请稍后维护".into()));
        assert!(control.dispatch("recover:owned", || Ok(true), &mut modules).is_err());
        assert!(host.recovery.borrow().is_some(), "退出已接管时不能消耗恢复凭据");

        let error = control.dispatch("recover:owned", || Ok(false), &mut modules).unwrap_err();
        assert!(error.contains(Key::CrossClipboardReceive.descriptor().name));
        assert!(error.contains(Key::CodeAgentToken.descriptor().name));
        assert!(error.contains(Key::ScheduledTasks.descriptor().name));
        let mut keys = [started.recv_timeout(Duration::from_secs(2)).unwrap(),
            started.recv_timeout(Duration::from_secs(2)).unwrap()];
        keys.sort_unstable_by_key(|key| key.as_str());
        assert_eq!(keys, [Key::CodeAgentToken, Key::ScheduledTasks]);
        assert_eq!(board.mode(), HostMode::Login);
        assert_eq!(board.capability(Key::CrossClipboardReceive), Some((false, Status::Failed)));
        assert!(!modules.foreground_activated, "恢复不能替代首屏激活");
        assert_eq!(control.dispatch("recover:owned", || Ok(false), &mut modules),
            Err("凭据已消费".into()));
        assert_eq!(host.root_reads.get(), 1);
        release.send(()).unwrap();
        modules.scheduled.take().unwrap().join().unwrap();
        modules.codeagent.take().unwrap().join().unwrap();
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn recovery_rechecks_configuration_and_plan_only_restores_tracked_owners() {
        let dir = tempfile::tempdir().unwrap();
        let mode = AtomicU8::new(MANUAL);
        let board = StatusBoard::new("stable".into(), HostMode::Manual);
        let maintenance = Maintenance::default();
        let host = IsolatedHost::new(Ok(dir.path().to_owned()));
        let control = ModuleControl { mode: &mode, maintenance: &maintenance, board: &board, host: &host };
        let (mut modules, started, _) = isolated_modules();
        host.recovery.replace(Some(RecoveryPlan {
            resident: true, autostart: false, modules: vec![RecoveryModule::Clipboard],
        }));
        assert_eq!(control.dispatch("recover:owned", || Ok(false), &mut modules), Ok(String::new()));
        assert_eq!(board.capability(Key::CrossClipboardReceive), Some((false, Status::Disabled)));
        assert_eq!(board.mode(), HostMode::Manual);
        assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));

        board.update(Key::SystemPressure, Status::Starting, None);
        assert!(plan_for(board.snapshot(), || panic!("尚未启动完成不能生成恢复清单")).unwrap_err().contains("仍有后台能力正在启动"));
        board.update(Key::SystemPressure, Status::Working, None);
        board.update(Key::CodeAgentToken, Status::Failed, Some("最近一次检查失败"));
        let plan = plan_for(board.snapshot(), || vec![
            Key::ScheduledTasks, Key::SystemPressure, Key::CodeAgentToken, Key::CrossClipboardReceive,
        ]).unwrap();
        assert!(plan.resident);
        assert!(!plan.autostart);
        assert_eq!(plan.modules, [RecoveryModule::ScheduledTasks, RecoveryModule::CodeAgent, RecoveryModule::Clipboard]);

        board.update_mode(HostMode::Retiring);
        assert!(plan_for(board.snapshot(), || panic!("收尾不能创建恢复清单")).unwrap_err().contains("临时推理仍在收尾"));
    }

    struct IsolatedHost {
        file_server_started: Cell<bool>,
        applied_file_server_ids: RefCell<Vec<String>>,
        file_server_apply_error: Cell<Option<&'static str>>,
        root: Result<PathBuf, String>,
        root_reads: Cell<usize>,
        migrations: Cell<usize>,
        recovery: RefCell<Option<RecoveryPlan>>,
        now: Cell<Instant>,
    }

    impl IsolatedHost {
        fn new(root: Result<PathBuf, String>) -> Self {
            Self {
                file_server_started: Cell::new(false), applied_file_server_ids: RefCell::new(Vec::new()),
                file_server_apply_error: Cell::new(None),
                root, root_reads: Cell::new(0), migrations: Cell::new(0), recovery: RefCell::new(None), now: Cell::new(Instant::now()),
            }
        }
    }

    impl ModuleHost for IsolatedHost {
        fn start_file_server(&self) { self.file_server_started.set(true); }

        fn file_server_status(&self) -> String {
            if self.file_server_started.get() { "监听中：端口 47863".into() } else { "等待后台常驻".into() }
        }

        fn apply_file_server(&self, id: &str) -> Result<(), String> {
            self.applied_file_server_ids.borrow_mut().push(id.into());
            self.file_server_apply_error.get().map_or(Ok(()), |error| Err(error.into()))
        }

        fn verify_stop(&self, path: &Path) -> Result<(), String> {
            if path == Path::new("owned") { Ok(()) } else { Err("维护方不匹配".into()) }
        }

        fn take_recovery(&self, path: &Path) -> Result<RecoveryPlan, String> {
            self.verify_stop(path)?;
            self.recovery.borrow_mut().take().ok_or("凭据已消费".into())
        }

        fn start_clipboard(&self) -> Result<Option<Receiver>, String> {
            self.root_reads.set(self.root_reads.get() + 1);
            self.root.clone().map(|_| None)
        }

        fn migrate_runtime(&self, state: &Arc<Mutex<RuntimeMigration>>) -> Result<(), String> {
            self.migrations.set(self.migrations.get() + 1);
            state.lock().unwrap().finished = true;
            Ok(())
        }

        fn now(&self) -> Instant { self.now.get() }

        fn wait(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
        }
    }

    struct ModuleWork {
        started: mpsc::Sender<Key>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    fn isolated_modules() -> (Modules<Arc<ModuleWork>>, mpsc::Receiver<Key>, mpsc::Sender<()>) {
        let (started, events) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let modules = Modules::new(Workers {
            context: Arc::new(ModuleWork { started, release: Mutex::new(wait) }),
            scheduled: |work| {
                work.started.send(Key::ScheduledTasks).map_err(|error| error.to_string())?;
                work.release.lock().unwrap().recv_timeout(Duration::from_secs(2)).map_err(|error| error.to_string())
            },
            pressure: |work| work.started.send(Key::SystemPressure).map_err(|error| error.to_string()),
            codeagent: |work| work.started.send(Key::CodeAgentToken).map_err(|error| error.to_string()),
            meeting: |_, _| panic!("观察和恢复不得运行预约"),
            recover_meeting: |_| Ok(()),
            center: |work| work.started.send(Key::CodeAgentCenter).unwrap(),
        });
        (modules, events, release)
    }

    #[test]
    fn fresh_meeting_can_start_while_previous_task_releases_resources() {
        struct Meetings {
            delivered: mpsc::Sender<String>,
            registered: Mutex<usize>,
            recovered: mpsc::Sender<()>,
        }
        let (delivered, tasks) = mpsc::channel();
        let (recovered, recovery) = mpsc::channel();
        let mut modules = Modules::new(Workers {
            context: Arc::new(Meetings {
                delivered,
                registered: Mutex::new(0),
                recovered,
            }),
            meeting: |meetings, task| {
                *meetings.registered.lock().unwrap() += 1;
                meetings.delivered.send(task.to_owned()).map_err(|error| error.to_string())
            },
            recover_meeting: |meetings| meetings.recovered.send(()).map_err(|error| error.to_string()),
            scheduled: |_| panic!("会议不能启动计划任务"),
            pressure: |_| panic!("会议不能启动系统压力服务"),
            codeagent: |_| panic!("会议不能启动代理服务"),
            center: |_| panic!("会议不能检查固定中心"),
        });
        let mode = AtomicU8::new(TEMPORARY);
        let maintenance = Maintenance::default();
        let board = StatusBoard::new("meeting".into(), HostMode::Temporary);
        let host = IsolatedHost::new(Err("未配置数据目录".into()));
        let control = ModuleControl { mode: &mode, maintenance: &maintenance, board: &board, host: &host };
        let first = "11111111-1111-1111-1111-111111111111";
        let second = "22222222-2222-2222-2222-222222222222";
        let first_request = format!("meeting:{first}");
        let second_request = format!("meeting:{second}");
        let request = |modules: &mut Modules<Arc<Meetings>>, command: &str, paused| {
            control.dispatch(command, || Ok(paused), modules)
        };
        assert!(request(&mut modules, &first_request, false)
            .unwrap_err()
            .contains("独立命令行"));
        assert!(matches!(recovery.try_recv(), Err(mpsc::TryRecvError::Empty)));
        request(&mut modules, background_runtime::RESIDENT_REQUEST, false).unwrap();
        recovery.recv_timeout(Duration::from_secs(2)).unwrap();
        request(&mut modules, background_runtime::LOGIN_REQUEST, false).unwrap();
        let status = request(&mut modules, "clipboard:status", false).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["entries"], serde_json::json!([]));
        for (command, error) in [
            ("welink-forwarding:suspend", "不支持此 WeLink 后台请求"),
            ("red-zone-clipboard:suspend", "不支持此红区粘贴板请求"),
        ] {
            assert_eq!(request(&mut modules, command, false), Err(error.into()));
        }
        request(&mut modules, &first_request, false).unwrap();
        assert_eq!(tasks.recv_timeout(Duration::from_secs(2)).unwrap(), first);
        assert!(request(&mut modules, &second_request, true)
            .unwrap_err()
            .contains("正在退出"));
        assert!(matches!(tasks.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(*modules.workers.context.registered.lock().unwrap(), 1);
        request(&mut modules, &second_request, false).unwrap();
        assert_eq!(*modules.workers.context.registered.lock().unwrap(), 2);
        assert_eq!(tasks.recv_timeout(Duration::from_secs(2)).unwrap(), second);
        assert!(matches!(recovery.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn exited_module_reports_failure_in_request_diagnostics() {
        let ((), diagnostics) = crate::service::record_test_logs(|| {
            launch_module(Role::Meeting, || Err("任务清理失败".into()))
                .unwrap()
                .join()
                .unwrap();
        });
        assert!(diagnostics.iter().any(|fields| {
            fields
                .get("module")
                .is_some_and(|module| module == Key::MeetingBooking.as_str())
                && fields
                    .get("reason")
                    .is_some_and(|error| error.contains("任务清理失败"))
        }));
    }

    #[test]
    fn only_live_temporary_host_can_be_promoted_and_first_promotion_wins() {
        for (request, expected) in [
            (background_runtime::LOGIN_REQUEST, AUTOSTART),
            (background_runtime::RESIDENT_REQUEST, MANUAL),
        ] {
            let mode = AtomicU8::new(TEMPORARY);
            assert!(route(&mode, "clipboard:status", || Ok(false))
                .unwrap_err()
                .contains("独立命令行"));
            assert_eq!(
                route(&mode, request, || Ok(false)).unwrap(),
                Route::Promoted
            );
            let other = if request == background_runtime::LOGIN_REQUEST {
                background_runtime::RESIDENT_REQUEST
            } else {
                background_runtime::LOGIN_REQUEST
            };
            assert_eq!(route(&mode, other, || Ok(false)).unwrap(), Route::Promoted);
            assert_eq!(mode.load(Ordering::Acquire), expected);
            assert_eq!(
                route(&mode, "clipboard:status", || Ok(false)).unwrap(),
                Route::Clipboard("status")
            );
        }
        let mode = AtomicU8::new(RETIRING);
        assert_eq!(route(&mode, background_runtime::LOGIN_REQUEST, || Ok(false)), Ok(Route::Retiring));
        assert!(route(&mode, background_runtime::LOGIN_REQUEST, || Ok(true)).unwrap_err().contains("正在退出"));
        assert!(route(&mode, background_runtime::RESIDENT_REQUEST, || Ok(false))
            .unwrap_err()
            .contains("正在退出"));
        assert!(route(&mode, "meeting", || Ok(false))
            .unwrap_err()
            .contains("独立命令行"));
        assert_eq!(route(&mode, background_runtime::ACTIVATE_REQUEST, || Ok(false)), Ok(Route::Retiring));
        assert!(route(&mode, background_runtime::ACTIVATE_REQUEST, || Ok(true)).unwrap_err().contains("正在退出"));
        assert_eq!(mode.load(Ordering::Acquire), RETIRING);
    }

    #[test]
    fn module_routes_require_idle_host_and_correct_argument_shape() {
        let mode = AtomicU8::new(MANUAL);
        assert_eq!(
            route(&mode, "maintenance-stop:test-attempt", || Ok(true)),
            Ok(Route::MaintenanceHandoff("test-attempt"))
        );
        assert!(route(&mode, background_runtime::LOGIN_REQUEST, || Ok(true))
            .unwrap_err()
            .contains("正在退出"));
        let task = "11111111-2222-3333-4444-555555555555";
        for (command, expected) in [
            ("clipboard:copy:42", Route::Clipboard("copy:42")),
            ("welink-forwarding:stop", Route::Welink("stop")),
            ("red-zone-clipboard:status", Route::RedClipboard("status")),
            ("scheduled-tasks", Route::Service(Role::Scheduled, "")),
            ("system-pressure:", Route::Service(Role::Pressure, "")),
            ("codeagent", Route::Service(Role::Codeagent, "")),
            (
                "meeting:11111111-2222-3333-4444-555555555555",
                Route::Service(Role::Meeting, task),
            ),
        ] {
            assert_eq!(route(&mode, command, || Ok(false)), Ok(expected));
        }
        for command in [
            "meeting",
            "meeting:1234",
            "codeagent:stop",
            "system-pressure:now",
            "unknown",
        ] {
            assert!(route(&mode, command, || Ok(false))
                .unwrap_err()
                .contains("不支持"));
        }
    }

    #[test]
    fn maintenance_preserves_busy_rejection_and_does_not_accept_missing_host() {
        let inactive = Maintenance::default();
        let request = |host: &Maintenance, timeout| {
            request_maintenance(host, "test-attempt".into(), timeout)
        };
        assert!(request(&inactive, Duration::ZERO)
            .unwrap_err()
            .contains("独立 OCR"));
        for outcome in [Ok(()), Err("当前有截图".into())] {
            let (send, receive) = mpsc::channel();
            let pending = Arc::new(Mutex::new(Some(send)));
            std::thread::scope(|scope| {
                let reply_value = outcome.clone();
                scope.spawn(move || {
                    let super::super::Command::MaintenanceHandoff(path, reply) = receive.recv().unwrap() else {
                        panic!("后台应收到维护请求");
                    };
                    assert_eq!(path, std::path::Path::new("test-attempt"));
                    reply.send(reply_value).unwrap();
                });
                assert_eq!(
                    request(&pending, Duration::from_secs(2)),
                    outcome.clone().map(|()| String::new())
                );
            });
        }
        let (send, receive) = mpsc::channel();
        let host = Arc::new(Mutex::new(Some(send)));
        assert!(request(&host, Duration::ZERO)
            .unwrap_err()
            .contains("答复超时"));
        drop(receive);
        assert!(request(&host, Duration::ZERO)
            .unwrap_err()
            .contains("正在退出"));

        let (send, receive) = mpsc::channel();
        let host = Arc::new(Mutex::new(Some(send)));
        std::thread::scope(|scope| {
            let retiring = host.clone();
            scope.spawn(move || {
                let request = receive.recv().unwrap();
                // 等待回执不能占用维护槽，后台仍须能停收新的维护请求。
                *retiring.try_lock().unwrap() = None;
                drop(request);
            });
            assert_eq!(
                request(&host, Duration::from_secs(2)),
                Err("后台维护回执通道已关闭".into())
            );
        });
    }

    #[test]
    fn clipboard_handoff_failure_is_reported_without_an_attached_receiver() {
        let board = StatusBoard::new("clipboard-failure".into(), HostMode::Manual);
        let mut clipboard = None;
        let result = clipboard_command(&mut clipboard, "", &board, || {
            Err("无法启动接收线程".into())
        });
        assert_eq!(result, Err("无法启动接收线程".into()));
        assert_eq!(board.capability(Key::CrossClipboardReceive), Some((false, Status::Failed)));
        assert!(clipboard.is_none());
    }

    #[test]
    fn clipboard_controls_preserve_log_identity_and_bound_user_visible_text() {
        struct Inbox {
            copied: RefCell<Option<String>>,
            refreshed: bool,
        }
        impl ClipboardReceiver for Inbox {
            fn reload(&mut self) -> Result<(), String> {
                self.refreshed = true;
                Ok(())
            }
            fn status(&self) -> ReceiveStatus {
                ReceiveStatus {
                    status: if self.refreshed { "暂停" } else { "接收" }.into(),
                    error: "错".repeat(401),
                    entries: vec!["current:42".into()],
                }
            }
            fn log(&self, id: &str) -> Result<Arc<str>, String> {
                matches!(id, "current:42" | "batch")
                    .then(|| {
                        ReceiveLog {
                    id: id.into(),
                    at: 0,
                    time: String::new(),
                    result: "成功".into(),
                    summary: "文".repeat(401),
                    details: if id == "batch" {
                        vec!["未转换：\n\"附件\"".repeat(900), "末项".into()]
                    } else {
                        vec!["原件未生成文本".into()]
                    },
                    size: "200 B".into(),
                    elapsed: String::new(),
                    can_copy: true,
                }
                    })
                    .ok_or("剪贴板日志已失效")?
                    .control_json()
            }
            fn copy(&self, id: &str) -> Result<(), String> {
                if id != "current:42" {
                    return Err("未找到内容".into());
                }
                self.copied.replace(Some(id.into()));
                Ok(())
            }
        }

        let mut inbox = None;
        clipboard_command_with(&mut inbox, "", || Ok(None)).unwrap();
        assert_eq!(
            clipboard_command_with(&mut inbox, "attached", || panic!("查询不可启动接收")),
            Ok("false".into())
        );
        assert!(
            clipboard_command_with(&mut inbox, "copy:42", || panic!("查询不可启动接收"))
                .unwrap_err()
                .contains("未开启")
        );
        clipboard_command_with(&mut inbox, "", || {
            Ok(Some(Inbox {
                copied: RefCell::new(None),
                refreshed: false,
            }))
        })
        .unwrap();
        let dispatch = |inbox: &mut Option<Inbox>, action| {
            clipboard_command_with(inbox, action, || panic!("接收器已运行"))
        };
        assert_eq!(dispatch(&mut inbox, "attached"), Ok("true".into()));
        let mut activated = true;
        initial_actions(&mut activated, |key| {
            if key == Key::CrossClipboardReceive {
                dispatch(&mut inbox, "")?;
            }
            Ok(())
        }).unwrap();
        let status: Value = serde_json::from_str(&dispatch(&mut inbox, "status").unwrap()).unwrap();
        assert_eq!(status["status"], "暂停");
        assert_eq!(status["entries"], serde_json::json!(["current:42"]));
        assert_eq!(status["error"], "错".repeat(400));
        let log: Value = serde_json::from_str(&dispatch(&mut inbox, "log:current:42").unwrap()).unwrap();
        assert_eq!(log["id"], "current:42");
        assert_eq!(log["details"], serde_json::json!(["原件未生成文本"]));
        assert_eq!(log["summary"], "文".repeat(400));
        let mut json = String::new();
        let mut action = "log:batch".to_owned();
        loop {
            let frame =
                clipboard_command_with(&mut inbox, &action, || panic!("接收器已运行")).unwrap();
            assert!(frame.len() + 2 <= 4096);
            assert!(!frame.contains('\n'));
            if let Some(last) = frame.strip_prefix('=') {
                json.push_str(last);
                break;
            }
            let part = frame.strip_prefix('+').unwrap();
            assert!(!part.is_empty());
            json.push_str(part);
            action = format!("log:batch@{}", json.len());
        }
        let batch: ReceiveLog = serde_json::from_str(&json).unwrap();
        assert_eq!(
            batch.details,
            ["未转换：\n\"附件\"".repeat(900), "末项".into()]
        );
        assert!(batch.can_copy);
        assert!(dispatch(&mut inbox, "log:43")
            .unwrap_err()
            .contains("已失效"));
        assert!(dispatch(&mut inbox, "copy:43")
            .unwrap_err()
            .contains("未找到内容"));
        assert!(dispatch(&mut inbox, "copy:prior:42")
            .unwrap_err()
            .contains("未找到内容"));
        assert!(dispatch(&mut inbox, "copy")
            .unwrap_err()
            .contains("请求无效"));
        assert!(dispatch(&mut inbox, "erase:42")
            .unwrap_err()
            .contains("不受支持"));
        dispatch(&mut inbox, "copy:current:42").unwrap();
        assert_eq!(inbox.unwrap().copied.into_inner().as_deref(), Some("current:42"));
    }
}
