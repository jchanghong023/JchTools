//! 工具箱的会话后台宿主：控制、托盘、更新时钟及共享引擎。
//! 截图是同一事件循环上的业务模块，不是正常激活或命令行推理的前提。

mod autostart;
mod clipboard;
mod host_control;
mod inference;
mod power;
mod protocol;
mod runtime;
mod settings;
mod settings_flow;
mod tasks;
mod tray;
mod update;
mod update_prompt;
mod windows_ui;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use jchtools_foundation::app_exit::ExitGuard;
mod modules;
use serde_json::Value;

pub use autostart::maintenance_autostart;
use inference::worker;
use settings::{root, save_launcher, Settings};

use crate::capture_win::BgrImage;
use crate::result_window::{ProgressWindow, ResultWindowHandle, SettingsWindow};

const DEFAULT_COPY_HOTKEY: &str = "Ctrl+Alt+C";
const DEFAULT_MAX_IMAGE_BYTES: usize = 1_000_000;
/// 单次识别错误（O-30 分类：取消 / 超时 / 推理失败 / 子进程退出；消息不含图像内容）。
#[derive(Debug, Clone)]
pub(crate) enum OcrError {
    /// 用户取消：结果窗即刻恢复；共享 Xberg 保持运行，服务随后检查模型状态，
    /// 仍就绪则复用，否则按 O-13 重载。
    Cancelled,
    /// 识别请求超时：仅结束本次请求，连接不可复用；共享 Xberg 不被终止，
    /// 模型降级为错误并保留重试入口，避免自动循环重试挂起请求。
    TimedOut(String),
    /// 共享推理进程已退出：连接死亡、模型不可再复用，须降级为错误并保留重试
    /// 入口（O-13）；与单次 [`OcrError::Backend`] 失败（模型保持就绪）分类处理。
    ProcessExited(String),
    /// 单次推理失败（模型仍可复用）。
    Backend(String),
    /// 当前请求未被推理槽受理；保持模型可复用。
    Busy(String),
    /// 共享代理通信失败，当前客户端不可安全复用。
    Communication(String),
    /// 模型或其资产在运行中失效，保留重新加载入口。
    ModelFailure(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "用户取消识别"),
            // 各失败变体的消息都已是完整用户可读文案（ClientError::Display）。
            Self::TimedOut(message)
            | Self::ProcessExited(message)
            | Self::Backend(message)
            | Self::Busy(message)
            | Self::Communication(message)
            | Self::ModelFailure(message) => {
                write!(formatter, "{message}")
            }
        }
    }
}

impl OcrError {
    fn diagnostic_kind(&self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::TimedOut(_) => "timeout",
            Self::ProcessExited(_) => "process_exited",
            Self::Backend(_) => "backend",
            Self::Busy(_) => "scene_busy",
            Self::Communication(_) => "communication",
            Self::ModelFailure(_) => "asset_invalid",
        }
    }
}

/// 加载失败分类（O-13：未初始化与错误分别有对应的界面入口）。
#[derive(Debug, Clone)]
pub(crate) enum LoadFailure {
    /// 推理组件未安装或未配置：需在设置页检查并修复随包资产。
    NotConfigured(String),
    /// 组件在位但启动/预热失败：保留「重新加载模型」重试入口，不联网。
    Failed(String),
}

impl LoadFailure {
    fn message(&self) -> &str {
        match self {
            Self::NotConfigured(message) | Self::Failed(message) => message,
        }
    }
}

pub(crate) enum Command {
    Pipe(Value, mpsc::SyncSender<Value>, tracing::Span),
    MaintenanceHandoff(PathBuf, mpsc::SyncSender<Result<(), String>>),
    MaintenanceStopped(Result<ExitGuard, String>, mpsc::SyncSender<Result<(), String>>),
    CaptureRequested,
    CopyCaptureRequested,
    Image(BgrImage, (i32, i32, i32, i32)),
    CancelledSelection,
    CaptureFailed(String),
    ModelLoaded(Result<(), LoadFailure>),
    OcrFinished(Result<Option<String>, OcrError>, (i32, i32, i32, i32)),
    CopyFinished(u64, Result<usize, String>),
    WorkerStopped(tracing::Span),
    WorkerStopFailed(tracing::Span, String),
    TrayStopped,
    ExitProgress(String),
    HotkeyUnavailable(String),
    OpenMain,
    OpenSettings,
    InitializeAssets,
    RetryModel,
    CancelRecognition,
    CloseSettings,
    ForceExitRequested,
    ForceExitFinished(Result<(), String>),
    ToggleAutostart,
    ExitRequested,
    ExitWaiting(mpsc::SyncSender<()>, bool),
    ExitCoordinated(Result<Option<ExitGuard>, String>),
    /// 托盘热键替换的迟到回执（S8-01）：保存流程进入待确认后由等待线程派发。
    HotkeyReplaced(Result<(), String>),
    /// 等待托盘回执超过提示时限，仍须保留通道等待明确终态。
    HotkeyReceiptTimedOut,
    CopyHotkeyReplaced(Result<(), String>),
    CopyHotkeyReceiptTimedOut,
}

/// 等待托盘确认候选组合已经注册并持久化，才更新生效值。
struct PendingHotkey {
    hotkey: String,
}

struct PendingCopyHotkey {
    hotkey: String,
    max_image_bytes: usize,
}

/// 剪贴板发布与取消共用同一把锁，发布成功后只能等待完成回执。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyState {
    Active,
    Cancelled,
    Published,
}

struct CopyTask {
    generation: u64,
    max_image_bytes: usize,
    sequence: u32,
    state: Arc<Mutex<CopyState>>,
}

/// 排队期间只持有 span，不进入；出队先关闭队列 span，再进入任务上下文。
struct QueuedTaskSpan {
    parent: tracing::Span,
    #[cfg(feature = "perf-tracing")]
    queue: tracing::Span,
    #[cfg(feature = "perf-tracing")]
    diagnostic: tracing::Span,
}

impl QueuedTaskSpan {
    fn new(parent: tracing::Span, queue_stage: &'static str) -> Self {
        #[cfg(feature = "perf-tracing")]
        let queue = tracing::info_span!(
            target: "perf", parent: &parent, "screenshot_queue", queue_stage
        );
        #[cfg(not(feature = "perf-tracing"))]
        let _ = queue_stage;
        Self {
            parent,
            #[cfg(feature = "perf-tracing")]
            queue,
            #[cfg(feature = "perf-tracing")]
            diagnostic: tracing::Span::current(),
        }
    }

    fn dequeue(self) -> tracing::Span {
        #[cfg(feature = "perf-tracing")]
        drop(self.queue);
        self.parent
    }
}

enum Work {
    Load(tracing::Span),
    Recognize(BgrImage, (i32, i32, i32, i32), QueuedTaskSpan),
    PauseKeepalive,
    ResumeKeepalive,
    Stop,
    StopAfterUpdateHandoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelState {
    Uninitialized,
    Loading,
    Ready,
    Error,
}
impl ModelState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Uninitialized => "uninitialized",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }
}

/// 截图任务的活动阶段；等待模型与已交付推理均属于 Processing。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityPhase {
    Idle,
    /// Trigger 已派发，等待框选的终态回执。
    Selecting,
    /// 已收到截图，等待模型或推理完成；托盘退出不能终结此阶段。
    Processing,
    Copying,
}

struct Service {
    root: PathBuf,
    commands: mpsc::Sender<Command>,
    self_weak: std::rc::Weak<std::cell::RefCell<Service>>,
    settings: Settings,
    tray: tray::TrayHandle,
    updates: Option<update::Updates>,
    work: mpsc::Sender<Work>,
    cancel: Arc<AtomicBool>,
    cancel_generation: Arc<AtomicU64>,
    model: ModelState,
    model_error: Option<String>,
    pending_image: Option<(BgrImage, (i32, i32, i32, i32))>,
    phase: ActivityPhase,
    copy_task: Option<CopyTask>,
    copy_jobs: std::collections::HashSet<u64>,
    diagnostic_task: Option<(tracing::Span, Instant)>,
    #[cfg(feature = "perf-tracing")]
    perf_task: Option<tracing::Span>,
    result: Option<ResultWindowHandle>,
    old_result_visible: bool,
    progress: Option<ProgressWindow>,
    settings_window: Option<SettingsWindow>,
    last_theme_sync: Instant,
    exit_pending: Option<Instant>,
    exit_preparing: bool,
    exit_guard: Option<ExitGuard>,
    exit_error: Option<String>,
    exit_progress: Option<String>,
    force_exit_in_progress: bool,
    exit_for_update: bool,
    exit_stop_sent: bool,
    stop_retry_needed: bool,
    pending_hotkey: Option<PendingHotkey>,
    pending_copy_hotkey: Option<PendingCopyHotkey>,
    copy_settings_error: Option<String>,
}

fn selection_cancel_is_current(
    cancel: &AtomicBool,
    generation_token: &AtomicU64,
    generation: u64,
) -> bool {
    generation_token.load(Ordering::Acquire) == generation && cancel.load(Ordering::Acquire)
}

/// 主窗口关闭不会调用此函数的退出；托盘退出才释放后台常驻模型。
#[derive(Default)]
pub struct ProcessInstance(Option<protocol::InstanceGuard>);

pub fn run_service(
    autostart: bool,
    ownership: &mut ProcessInstance,
) -> Result<Option<ExitGuard>, String> {
    run_service_logged(autostart, || {
        route_start(
            autostart,
            protocol::claim_instance,
            || {
                use jchtools_foundation::app_exit;
                if let Err(reason) = app_exit::maintenance::require_install_ready() {
                    tracing::warn!(event = "background_launch_skipped", stage = "install_readiness",
                        reason = %jchtools_foundation::logging::safe_error(&reason), "等待期间安装状态改变，未接管后台");
                    return Ok(false);
                }
                if app_exit::exiting().map_err(|error| service_failure(error, "exit_check"))? {
                    tracing::info!(event = "background_launch_skipped", stage = "exit_check",
                        reason = "application_exiting", "应用正在退出，未接管后台");
                    return Ok(false);
                }
                Ok(true)
            },
            |request, timeout| {
                let endpoint = jchtools_foundation::app_exit::ControlEndpoint::Background;
                if autostart {
                    let reply = endpoint.request_if_present_waiting_for_retirement(request, timeout)?;
                    if reply.is_none() {
                        // 也可能是锁已被占用、控制管道尚未就绪。
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Ok(reply)
                } else {
                    endpoint.request(request).map(Some)
                }
            },
            |instance| {
                ownership.0 = Some(instance);
                run_resident(autostart, None)
            },
        )
    })
}

fn run_service_logged(
    autostart: bool,
    run: impl FnOnce() -> Result<Option<ExitGuard>, String>,
) -> Result<Option<ExitGuard>, String> {
    let span = crate::logging::operation_span("snap_ocr_service", "run");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(event = "ocr_service_started", autostart, "截图后台服务启动");
    let outcome = run();
    if outcome.is_ok() {
        tracing::info!(
            event = "ocr_service_stopped",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图后台服务已结束"
        );
    } else {
        tracing::error!(
            event = "ocr_service_failed",
            error_type = "service",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图后台服务未正常完成"
        );
    }
    outcome
}

fn service_failure(error: String, stage: &'static str) -> String {
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "screenshot_service_stage_failed",
        stage,
        result = "failed",
        "截图服务阶段失败"
    );
    tracing::error!(
        event = "ocr_service_stage_failed",
        stage,
        error_type = "initialization",
        reason = %crate::logging::safe_error(&error),
        "截图服务阶段失败"
    );
    error
}

/// 服务事件循环的每个计时心跳：泵送控制命令并执行停止检查与界面刷新。
fn service_timer_tick(
    rx: &mpsc::Receiver<Command>,
    service: &std::rc::Rc<std::cell::RefCell<Service>>,
    timer_span: &tracing::Span,
) {
    let _entered = timer_span.enter();
    while let Ok(command) = rx.try_recv() {
        service.borrow_mut().handle(command);
    }
    {
        let mut current = service.borrow_mut();
        current.stop_worker();
        current.release_closed_result();
        current.refresh_theme_if_due();
        current.publish_screenshot_status();
    }
    let current = service.borrow();
    if let Some(window) = current.settings_window.as_ref() {
        window.set_force_exit_available(current.can_force_exit());
    }
}

fn route_start<I>(
    autostart: bool,
    mut claim: impl FnMut() -> Result<Option<I>, String>,
    mut can_take_over: impl FnMut() -> Result<bool, String>,
    mut notify: impl FnMut(&str, Duration) -> Result<Option<String>, String>,
    run: impl FnOnce(I) -> Result<Option<ExitGuard>, String>,
) -> Result<Option<ExitGuard>, String> {
    let request = if autostart {
        jchtools_foundation::background_runtime::LOGIN_REQUEST
    } else {
        jchtools_foundation::background_runtime::RESIDENT_REQUEST
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut waited = false;
    loop {
        let instance = claim().map_err(|error| service_failure(error, "claim_instance"))?;
        // 等待可能跨过维护或退出起点，取得锁与向新持有者转交都须重新核准。
        if waited && !can_take_over()? {
            return Ok(None);
        }
        if let Some(instance) = instance {
            return run(instance);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("等待已有后台接管登录启动超时".into());
        }
        if notify(request, remaining)?.is_some() {
            return Ok(None);
        }
        waited = true;
    }
}

/// 独立 CLI 不初始化托盘、热键和调度；常驻入口可以接管现有引擎。
pub fn run_temporary(ownership: &mut ProcessInstance) -> Result<Option<ExitGuard>, String> {
    let instance = protocol::claim_instance().map(|claimed| claimed.map(|claimed| {
        ownership.0 = Some(claimed);
    }));
    run_temporary_with(
        instance,
        |mode, maintenance| {
            runtime::init(runtime::HostMode::Temporary);
            modules::listen(mode, maintenance)
        },
        || {
            crate::xberg_runtime::start_in_host()?;
            runtime::publish_temporary_engine();
            Ok(())
        },
        |mode| {
            temporary_promotion(
                mode,
                jchtools_foundation::background_runtime::host(),
                Instant::now() + Duration::from_secs(3),
                Instant::now,
                || {
                    if jchtools_foundation::background_runtime::host().is_some_and(|host| host.mode() == runtime::HostMode::Temporary) {
                        runtime::publish_temporary_engine();
                    }
                    std::thread::sleep(Duration::from_millis(25));
                },
                |reserve| crate::xberg_runtime::retire_idle_host_if(reserve),
            )
        },
        |autostart, (), maintenance| run_resident(autostart, maintenance),
    )
}

fn run_temporary_with<I>(
    instance: Result<Option<I>, String>,
    listen: impl FnOnce(Arc<std::sync::atomic::AtomicU8>, modules::Maintenance) -> Result<(), String>,
    launch: impl FnOnce() -> Result<(), String>,
    promote: impl FnOnce(&std::sync::atomic::AtomicU8) -> Result<Option<bool>, String>,
    resident: impl FnOnce(bool, I, Option<modules::Maintenance>) -> Result<Option<ExitGuard>, String>,
) -> Result<Option<ExitGuard>, String> {
    use std::sync::atomic::AtomicU8;
    let Some(instance) =
        instance.map_err(|error| service_failure(error, "temporary_claim_instance"))?
    else {
        return Ok(None);
    };
    let mode = Arc::new(AtomicU8::new(modules::TEMPORARY));
    let maintenance = modules::Maintenance::default();
    listen(Arc::clone(&mode), maintenance.clone())
        .map_err(|error| service_failure(error, "temporary_control_listener"))?;
    launch().map_err(|error| service_failure(error, "temporary_engine_host"))?;
    match promote(&mode)? {
        Some(autostart) => resident(autostart, instance, Some(maintenance)),
        None => Ok(None),
    }
}

/// `None` 仅在引擎确认已安全退役后返回。
fn temporary_promotion(
    mode: &std::sync::atomic::AtomicU8,
    board: Option<&jchtools_foundation::background_runtime::StatusBoard>,
    grace: Instant,
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(),
    mut retire: impl FnMut(&dyn Fn() -> bool) -> Result<bool, String>,
) -> Result<Option<bool>, String> {
    loop {
        let current = mode.load(Ordering::Acquire);
        if matches!(current, modules::AUTOSTART | modules::MANUAL) {
            return Ok(Some(current == modules::AUTOSTART));
        }
        if current == modules::RETIRING || now() >= grace {
            let reserve = || {
                if mode.compare_exchange(modules::TEMPORARY, modules::RETIRING, Ordering::AcqRel, Ordering::Acquire).is_err() {
                    return false;
                }
                if let Some(board) = board {
                    runtime::publish_retirement(board);
                }
                true
            };
            match retire(&reserve) {
                Ok(true) => return Ok(None),
                Ok(false) => {}
                Err(error) => {
                    if current != modules::RETIRING {
                        tracing::warn!(%error, "临时引擎终止仍未确认");
                    }
                }
            }
        }
        wait();
    }
}

fn run_resident(
    autostart: bool,
    maintenance: Option<modules::Maintenance>,
) -> Result<Option<ExitGuard>, String> {
    // 仅由实际常驻的实例接手，包含从临时推理提升的后台。
    #[cfg(windows)]
    let _cli_repair = jchtools_foundation::app_paths::repair_cli_while_resident();
    run_resident_with(autostart, maintenance, std::env::args(), &NativeResident)
}

trait ResidentHost {
    fn resume_background(&self) -> Result<(), String>;
    fn enable_dpi(&self) -> Result<(), String>;
    fn state_root(&self) -> Result<PathBuf, String>;
    fn init_runtime(&self, _autostart: bool) {}
    fn program_directory(&self) -> Option<PathBuf>;
    fn register_launcher(&self, launcher: Option<&std::path::Path>);
    fn start_control(&self, autostart: bool, maintenance: modules::Maintenance) -> Result<(), String>;
    fn inference(
        &self,
    ) -> impl FnOnce(&std::path::Path, &mpsc::Receiver<Work>, &mpsc::Sender<Command>, &AtomicBool)
           + Send
           + 'static;
    fn schedule(&self) -> Option<(update::Updates, mpsc::Receiver<update::ClockEvent>)>;
    fn start_tray(
        &self,
        commands: mpsc::Sender<Command>,
        settings: &Settings,
        autostart: bool,
        updates: Option<&update::Updates>,
    ) -> Result<tray::TrayHandle, String>;
    fn pipe(
        &self,
    ) -> impl FnOnce(&mpsc::Sender<Command>, &mpsc::SyncSender<Result<(), String>>) + Send + 'static;
    fn start_engine(&self) -> Result<(), String>;
    fn event_loop(
        &self,
        service: std::rc::Rc<std::cell::RefCell<Service>>,
        events: mpsc::Receiver<Command>,
    ) -> Result<(), String>;
}

struct NativeResident;

impl ResidentHost for NativeResident {
    fn resume_background(&self) -> Result<(), String> {
        crate::xberg_runtime::resume_background()
    }

    fn enable_dpi(&self) -> Result<(), String> {
        crate::capture_win::verify_per_monitor_v2()
    }

    fn state_root(&self) -> Result<PathBuf, String> {
        root()
    }

    fn init_runtime(&self, autostart: bool) {
        runtime::init(if autostart { runtime::HostMode::Login } else { runtime::HostMode::Manual });
        let _ = runtime::autostart_value();
    }

    fn program_directory(&self) -> Option<PathBuf> {
        std::env::current_exe().ok()?.parent().map(PathBuf::from)
    }

    fn register_launcher(&self, launcher: Option<&std::path::Path>) {
        // S9-11：截图期间只按完整路径隐藏对应主程序，不影响同名的其他实例。
        crate::capture_win::register_main_exe(launcher);
    }

    fn start_control(&self, autostart: bool, maintenance: modules::Maintenance) -> Result<(), String> {
        let mode = if autostart { modules::AUTOSTART } else { modules::MANUAL };
        modules::listen(Arc::new(std::sync::atomic::AtomicU8::new(mode)), maintenance)
    }

    fn inference(
        &self,
    ) -> impl FnOnce(&std::path::Path, &mpsc::Receiver<Work>, &mpsc::Sender<Command>, &AtomicBool)
           + Send
           + 'static {
        worker
    }

    fn schedule(&self) -> Option<(update::Updates, mpsc::Receiver<update::ClockEvent>)> {
        update::Updates::new()
    }

    fn start_tray(
        &self,
        commands: mpsc::Sender<Command>,
        settings: &Settings,
        autostart: bool,
        updates: Option<&update::Updates>,
    ) -> Result<tray::TrayHandle, String> {
        let result = tray::start(
            commands,
            settings.hotkey.clone(),
            settings.copy_hotkey.clone(),
            autostart,
            updates.map(update::Updates::clock),
        );
        Ok(result.unwrap_or_else(|error| {
            tracing::warn!(%error, "通知区不可用，保留更新与业务控制");
            runtime::publish_tray_failure();
            tray::TrayHandle::unavailable()
        }))
    }

    fn pipe(
        &self,
    ) -> impl FnOnce(&mpsc::Sender<Command>, &mpsc::SyncSender<Result<(), String>>) + Send + 'static
    {
        protocol::serve
    }

    fn start_engine(&self) -> Result<(), String> {
        crate::xberg_runtime::start_in_host()
    }

    fn event_loop(
        &self,
        service: std::rc::Rc<std::cell::RefCell<Service>>,
        events: mpsc::Receiver<Command>,
    ) -> Result<(), String> {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_window_attributes_hook(update_prompt::window_attributes)
            .select()
            .map_err(|error| format!("无法初始化后台窗口平台：{error}"))?;
        let timer = slint::Timer::default();
        let span = tracing::Span::current();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || service_timer_tick(&events, &service, &span),
        );
        // 无可见窗时仍继续驻留：只由托盘「退出」显式退出。
        power::while_resident(slint::run_event_loop_until_quit)
            .map_err(|_| "截图服务窗口事件循环失败".to_string())
    }
}

fn run_resident_with(
    autostart: bool,
    maintenance: Option<modules::Maintenance>,
    args: impl IntoIterator<Item = String>,
    host: &impl ResidentHost,
) -> Result<Option<ExitGuard>, String> {
    #[cfg(feature = "perf-tracing")]
    let startup = tracing::info_span!(target: "perf", "screenshot_resident_startup");
    #[cfg(feature = "perf-tracing")]
    let startup_entered = startup.enter();
    // 登录自启代表新一轮用户登录；只有取得单实例后才解除上次退出抑制。
    // 普通启动与后台保活必须继续尊重用户在本会话内的明确退出。
    if autostart {
        host.resume_background()
            .map_err(|error| service_failure(error, "autostart_resume_background"))?;
    }
    host.enable_dpi()
        .map_err(|error| service_failure(error, "dpi"))?;
    let root = host
        .state_root()
        .map_err(|error| service_failure(error, "state_root"))?;
    let mut settings = Settings::load(&root);
    configure_launcher(&root, &mut settings, args, host.program_directory().as_deref())?;
    host.register_launcher(settings.main_exe.as_deref());
    host.init_runtime(autostart);
    let (tx, rx) = mpsc::channel::<Command>();
    let hosted_engine = maintenance.is_some();
    let maintenance = maintenance.unwrap_or_default();
    *maintenance.lock().map_err(|_| "后台维护入口状态异常")? = Some(tx.clone());
    if !hosted_engine {
        host.start_control(autostart, maintenance)
            .map_err(|error| service_failure(error, "module_control"))?;
    }
    let (work_tx, work_rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    // 常驻线程只继承诊断上下文，不能持有启动 span 至服务退出。
    #[cfg(feature = "perf-tracing")]
    drop(startup_entered);
    let (updates, clock_events) = host.schedule().unzip();
    let tray = host
        .start_tray(tx.clone(), &settings, autostart, updates.as_ref())
        .map_err(|error| service_failure(error, "tray"))?;
    let mut service = Service::new(root, settings, tray, updates, tx.clone(), work_tx, cancel);
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let serve = host.pipe();
    drop(spawn_in_context(move || serve(&tx, &ready_tx)));
    wait_for_control_pipe(&ready_rx, Duration::from_secs(5))?;
    if let (Some(updates), Some(events)) = (&service.updates, clock_events) {
        updates.start(events);
    }
    if !hosted_engine {
        if let Err(error) = host.start_engine() {
            tracing::warn!(%error, "共享引擎控制未就绪；保留托盘和图片复制");
        }
    }
    // 截图管道未就绪时不能启动截图预热；线程的空闲心跳也可能自动唤起共享引擎。
    let infer = host.inference();
    let worker_root = service.root.clone();
    let worker_commands = service.commands.clone();
    let worker_cancel = service.cancel.clone();
    let worker_thread =
        spawn_in_context(move || infer(&worker_root, &work_rx, &worker_commands, &worker_cancel));
    service.begin_model_load();
    #[cfg(feature = "perf-tracing")]
    tracing::info!(target: "perf", event = "screenshot_service_ready", result = "success");
    tracing::info!(event = "ocr_service_ready", "截图后台服务已就绪");
    let service = std::rc::Rc::new(std::cell::RefCell::new(service));
    service.borrow_mut().self_weak = std::rc::Rc::downgrade(&service);
    #[cfg(feature = "perf-tracing")]
    {
        drop(startup);
    }
    let outcome = host
        .event_loop(service.clone(), rx)
        .map_err(|error| service_failure(error, "event_loop"));
    let mut service = service.borrow_mut();
    service.stop_updates();
    service.finish_task("cancelled", "event_loop_exit");
    outcome.map(|()| {
        if service.exit_guard.is_some() || service.exit_for_update {
            // 已收到正常停止回执（或线程已断开）；先完成工作线程的收尾日志。
            let _ = worker_thread.join();
        }
        service.exit_guard.take()
    })
}

fn spawn_in_context(job: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    let span = tracing::Span::current();
    std::thread::spawn(move || {
        let _entered = span.enter();
        job();
    })
}

fn configure_launcher(
    root: &std::path::Path,
    settings: &mut Settings,
    args: impl IntoIterator<Item = String>,
    program_dir: Option<&std::path::Path>,
) -> Result<(), String> {
    // 登录时未必打开过前台。整套换位后原目录可能仍在，不能让旧缓存把托盘带回旧版。
    if let Some(directory) = program_dir {
        let main = directory.join(jchtools_foundation::app_identity::DESKTOP_EXE);
        tracing::info!(event = "tray_launcher_selected", executable = %main.display(), source = "background_directory");
        settings.main_exe = Some(main);
        return Ok(());
    }
    let mut args = args.into_iter();
    if args.any(|arg| arg == "--main-exe") {
        if let Some(path) = args
            .next()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
        {
            save_launcher(root, &path).map_err(|error| service_failure(error, "save_launcher"))?;
            settings.main_exe = Some(path);
        }
    }
    Ok(())
}

fn wait_for_control_pipe(
    ready: &mpsc::Receiver<Result<(), String>>,
    timeout: Duration,
) -> Result<(), String> {
    ready
        .recv_timeout(timeout)
        .map_err(|error| {
            let (message, stage) = match error {
                mpsc::RecvTimeoutError::Timeout => ("截图控制管道启动超时", "pipe_ready_timeout"),
                mpsc::RecvTimeoutError::Disconnected => (
                    "截图控制管道启动已中止，未收到就绪回执",
                    "pipe_ready_disconnected",
                ),
            };
            service_failure(message.into(), stage)
        })?
        .map_err(|error| service_failure(error, "pipe_start"))
}

impl Service {
    fn new(
        root: PathBuf,
        settings: Settings,
        tray: tray::TrayHandle,
        updates: Option<update::Updates>,
        commands: mpsc::Sender<Command>,
        work: mpsc::Sender<Work>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            root,
            settings,
            tray,
            updates,
            commands,
            self_weak: std::rc::Weak::new(),
            work,
            cancel,
            cancel_generation: Arc::new(AtomicU64::new(0)),
            model: ModelState::Loading,
            model_error: None,
            pending_image: None,
            phase: ActivityPhase::Idle,
            copy_task: None,
            copy_jobs: std::collections::HashSet::new(),
            diagnostic_task: None,
            #[cfg(feature = "perf-tracing")]
            perf_task: None,
            result: None,
            old_result_visible: false,
            progress: None,
            settings_window: None,
            last_theme_sync: Instant::now(),
            exit_pending: None,
            exit_preparing: false,
            exit_guard: None,
            exit_error: None,
            exit_progress: None,
            force_exit_in_progress: false,
            exit_for_update: false,
            exit_stop_sent: false,
            stop_retry_needed: false,
            pending_hotkey: None,
            pending_copy_hotkey: None,
            copy_settings_error: None,
        }
    }
}

#[cfg(test)]
fn service_fixture(
    root: &std::path::Path,
) -> (Service, mpsc::Receiver<Work>, mpsc::Receiver<Command>) {
    let (commands, events) = mpsc::channel();
    let (work, received) = mpsc::channel();
    let service = Service::new(
        root.to_path_buf(),
        Settings::load(root),
        tray::TrayHandle::dead_for_test(),
        None,
        commands,
        work,
        Arc::new(AtomicBool::new(false)),
    );
    (service, received, events)
}

#[cfg(test)]
fn record_test_logs<T>(
    exercise: impl FnOnce() -> T,
) -> (T, Vec<std::collections::BTreeMap<String, String>>) {
    use std::collections::BTreeMap;
    use tracing::span::{Attributes, Id, Record};
    type Events = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

    struct Recorder {
        events: Events,
        next: AtomicU64,
    }

    struct Fields(BTreeMap<String, String>);

    impl tracing::field::Visit for Fields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }
    }

    impl tracing::Subscriber for Recorder {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(fields.0);
        }

        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    let events = Events::default();
    let result = tracing::subscriber::with_default(
        Recorder {
            events: events.clone(),
            next: AtomicU64::new(1),
        },
        exercise,
    );
    let entries = std::mem::take(
        &mut *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    (result, entries)
}

#[cfg(test)]
mod startup_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::AtomicU8;

    #[test]
    fn login_after_retirement_respects_new_maintenance_and_exit_gates() {
        for won in [true, false] {
            for gate in [Ok(false), Err("退出状态不可确认".to_owned())] {
                let waited = Cell::new(false);
                let result = route_start(
                    true,
                    || Ok((waited.get() && won).then_some(())),
                    || {
                        assert!(waited.get());
                        gate.clone()
                    },
                    |_, _| {
                        assert!(!waited.replace(true), "门禁建立后不得再转交");
                        Ok(None)
                    },
                    |()| panic!("门禁建立后不得启动常驻后台"),
                );
                assert!(waited.get());
                assert_eq!(result.map(|guard| guard.is_some()), gate);
            }
        }
    }

    #[test]
    fn login_reclaims_only_after_verified_retirement_or_yields_to_another_winner() {
        for won in [true, false] {
            let retired = Cell::new(false);
            let resident = Cell::new(false);
            let result = route_start(
                true,
                || Ok((retired.get() && won).then_some(())),
                || Ok(true),
                |request, _| {
                    assert_eq!(request, jchtools_foundation::background_runtime::LOGIN_REQUEST);
                    Ok(retired.replace(true).then(String::new))
                },
                |()| {
                    resident.set(true);
                    Ok(None)
                },
            );
            assert!(matches!(result, Ok(None)));
            assert!(retired.get());
            assert_eq!(resident.get(), won);
        }
    }

    #[test]
    fn second_invocation_notifies_existing_instance_and_propagates_failure() {
        for (autostart, expected) in [
            (false, jchtools_foundation::background_runtime::RESIDENT_REQUEST),
            (true, jchtools_foundation::background_runtime::LOGIN_REQUEST),
        ] {
            let seen = RefCell::new(String::new());
            let result = run_service_logged(autostart, || {
                route_start(
                    autostart,
                    || Ok(None::<()>),
                    || panic!("未等待退役，不重复检查"),
                    |request, _| {
                        seen.borrow_mut().push_str(request);
                        Err("后台正退出".into())
                    },
                    |()| panic!("已有实例时不得创建驻留服务"),
                )
            });
            assert_eq!(seen.into_inner(), expected);
            assert!(matches!(result, Err(reason) if reason == "后台正退出"));
        }
        let (result, logs) = record_test_logs(|| {
            run_service_logged(false, || {
                route_start(
                    false,
                    || Ok(None::<()>),
                    || panic!("未等待退役，不重复检查"),
                    |request, _| {
                        assert_eq!(request, jchtools_foundation::background_runtime::RESIDENT_REQUEST);
                        Ok(Some(String::new()))
                    },
                    |()| panic!("已有驻留进程，不应另起实例"),
                )
            })
        });
        assert!(matches!(result, Ok(None)));
        assert!(logs.iter().any(|fields| fields
            .get("event")
            .is_some_and(|event| event == "ocr_service_stopped")));
        assert!(!logs.iter().any(|fields| fields
            .get("event")
            .is_some_and(|event| event == "ocr_service_failed")));
    }

    #[test]
    fn busy_temporary_engine_returns_to_promotable_mode_after_grace() {
        let mode = AtomicU8::new(modules::TEMPORARY);
        let start = Instant::now();
        let now = Cell::new(start);
        let attempts = Cell::new(0);
        let promoted = temporary_promotion(
            &mode,
            None,
            start + Duration::from_secs(3),
            || now.get(),
            || {
                if now.get() == start {
                    now.set(start + Duration::from_secs(3));
                } else {
                    // 忙碌尝试结束后，登录才能接管同一引擎。
                    assert_eq!(
                        mode.swap(modules::AUTOSTART, Ordering::AcqRel),
                        modules::TEMPORARY
                    );
                }
            },
            |_| {
                assert_eq!(mode.load(Ordering::Acquire), modules::TEMPORARY);
                assert_eq!(now.get(), start + Duration::from_secs(3));
                attempts.set(attempts.get() + 1);
                Ok(false)
            },
        );
        assert_eq!(promoted, Ok(Some(true)));
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn foreground_takeover_wins_if_it_arrives_as_the_engine_reports_idle() {
        use jchtools_foundation::background_runtime::{HostMode, Status, StatusBoard};
        use jchtools_foundation::tool_catalog::CapabilityKey as Key;
        let mode = AtomicU8::new(modules::TEMPORARY);
        let board = StatusBoard::new("takeover".into(), HostMode::Temporary);
        board.update(Key::SharedInference, Status::Ready, None);
        let born = Instant::now();
        let mut original_engine_stopped = false;
        let result = temporary_promotion(
            &mode,
            Some(&board),
            born,
            || born,
            || {},
            |reserve| {
                assert_eq!(mode.swap(modules::MANUAL, Ordering::AcqRel), modules::TEMPORARY);
                board.update_mode(HostMode::Manual);
                if reserve() {
                    original_engine_stopped = true;
                    return Ok(true);
                }
                Ok(false)
            },
        );
        assert_eq!(result, Ok(Some(false)));
        assert!(!original_engine_stopped);
        assert_eq!(board.mode(), HostMode::Manual);
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Ready)));
    }

    #[test]
    fn unconfirmed_temporary_stop_keeps_admission_closed_until_the_original_engine_stops() {
        use jchtools_foundation::background_runtime::{HostMode, Status, StatusBoard};
        use jchtools_foundation::tool_catalog::CapabilityKey as Key;
        let mode = AtomicU8::new(modules::TEMPORARY);
        let board = StatusBoard::new("temporary".into(), HostMode::Temporary);
        let start = Instant::now();
        let attempts = Cell::new(0);
        let result = temporary_promotion(
            &mode, Some(&board), start, || start,
            || {
                assert_eq!(mode.load(Ordering::Acquire), modules::RETIRING);
                assert_eq!(board.mode(), HostMode::Retiring);
                assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Stopping)));
            },
            |reserve| {
                let prior = attempts.replace(attempts.get() + 1);
                if prior == 0 {
                    assert!(reserve());
                    Err("原引擎未确认".into())
                } else {
                    assert!(!reserve(), "不能重复包含已经在收尾的原引擎");
                    Ok(true)
                }
            },
        );
        assert_eq!(result, Ok(None));
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn temporary_start_propagates_control_failure_and_does_not_launch_a_second_host() {
        for (claim, expected) in [
            (Ok(None), None),
            (Err("租约不可用".to_owned()), Some("租约不可用")),
        ] {
            let result = run_temporary_with(
                claim,
                |_, _| panic!("没有租约时不能监听"),
                || panic!("没有租约时不能启动引擎"),
                |_| panic!("没有租约时不能接管"),
                |_, (), _| panic!("没有租约时不能驻留"),
            );
            assert_eq!(result.err().as_deref(), expected);
        }
        let result = run_temporary_with(
            Ok(Some(())),
            |_, _| Err("后台控制已占用".into()),
            || panic!("控制入口启动失败后不能创建引擎"),
            |_| panic!("不能升级未启动的后台"),
            |_, (), _| panic!("不能驻留"),
        );
        assert_eq!(result.unwrap_err(), "后台控制已占用");
    }

    #[test]
    fn temporary_engine_start_failure_does_not_admit_resident_and_is_logged_at_engine_stage() {
        let (result, logs) = record_test_logs(|| {
            run_temporary_with(
                Ok(Some(())),
                |_, _| Ok(()),
                || Err("引擎未能初始化".into()),
                |_| panic!("引擎启动失败不能接管"),
                |_, (), _| panic!("不能驻留没有引擎的临时宿主"),
            )
        });
        assert_eq!(result.unwrap_err(), "引擎未能初始化");
        assert!(logs.iter().any(|event| event
            .get("stage")
            .is_some_and(|stage| stage == "temporary_engine_host")));
    }

    #[test]
    fn temporary_promotion_passes_existing_maintenance_port_without_starting_another_host() {
        let maintenance = RefCell::new(None);
        let result = run_temporary_with(
            Ok(Some(())),
            |mode, port| {
                mode.store(modules::MANUAL, Ordering::Release);
                maintenance.replace(Some(port));
                Ok(())
            },
            || Ok(()),
            |mode| {
                let at = Instant::now();
                temporary_promotion(
                    mode,
                    None,
                    at,
                    || at,
                    || panic!("手动接管立即驻留"),
                    |_| panic!("已被接管的引擎不能停止"),
                )
            },
            |autostart, (), port| {
                assert!(!autostart);
                assert!(Arc::ptr_eq(
                    &port.unwrap(),
                    maintenance.borrow().as_ref().unwrap()
                ));
                Err("驻留启动异常".into())
            },
        );
        assert_eq!(result.unwrap_err(), "驻留启动异常");
    }

    #[test]
    fn temporary_host_retires_only_when_engine_confirms_idle() {
        let grace = Instant::now();
        let mode = RefCell::new(None);
        let result = run_temporary_with(
            Ok(Some(())),
            |state, _| {
                mode.replace(Some(state));
                Ok(())
            },
            || Ok(()),
            |state| {
                temporary_promotion(
                    state,
                    None,
                    grace,
                    || grace,
                    || panic!("空闲引擎可立即退役"),
                    |reserve| Ok(reserve()),
                )
            },
            |_, (), _| panic!("已空闲退出的临时后台不能变为驻留"),
        );
        assert!(matches!(result, Ok(None)));
        assert_eq!(
            mode.into_inner().unwrap().load(Ordering::Acquire),
            modules::RETIRING
        );
    }

    #[test]
    fn login_tray_opens_its_own_main_executable_without_a_launcher_or_with_an_old_copy() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let active = root.join("JchTools-update-131");
        std::fs::create_dir(&active)?;
        let old = root.join("JchTools.exe");
        let main = active.join("JchTools.exe");
        std::fs::write(&main, b"new")?;
        std::fs::write(&old, b"old")?;
        for saved in [false, true] {
            if saved { save_launcher(root, &old).unwrap(); }
            let mut settings = Settings::load(root);
            configure_launcher(root, &mut settings, [], Some(&active)).unwrap();
            assert_eq!(settings.main_exe.as_ref(), Some(&main));
        }
        Ok(())
    }

    #[test]
    fn launcher_handoff_does_not_overwrite_saved_path_with_invalid_arguments() -> std::io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let old = temp.path().join("old.exe");
        let new = temp.path().join("new.exe");
        std::fs::write(&old, b"")?;
        std::fs::write(&new, b"")?;
        save_launcher(temp.path(), &old).unwrap();
        let mut settings = Settings::load(temp.path());
        configure_launcher(
            temp.path(),
            &mut settings,
            ["--main-exe".into(), "new.exe".into()],
            None,
        )
        .unwrap();
        assert_eq!(settings.main_exe, Some(old.clone()));
        assert_eq!(Settings::load(temp.path()).main_exe, Some(old.clone()));
        let args = ["--main-exe".into(), new.to_string_lossy().into_owned()];
        let staging = temp.path().join("launcher.json.new");
        std::fs::create_dir(&staging)?;
        let (result, logs) =
            record_test_logs(|| configure_launcher(temp.path(), &mut settings, args.clone(), None));
        assert!(result.is_err());
        assert!(logs.iter().any(|fields| fields
            .get("stage")
            .is_some_and(|stage| stage == "save_launcher")));
        assert_eq!(settings.main_exe, Some(old.clone()));
        assert_eq!(Settings::load(temp.path()).main_exe, Some(old));
        std::fs::remove_dir(staging)?;
        configure_launcher(temp.path(), &mut settings, args, None).unwrap();
        assert_eq!(settings.main_exe, Some(new.clone()));
        assert_eq!(Settings::load(temp.path()).main_exe, Some(new));
        Ok(())
    }

    #[test]
    fn startup_diagnostics_keep_failure_stage_and_do_not_publish_sensitive_error() {
        let (send, receive) = mpsc::sync_channel(1);
        let sensitive = "https://user:private-password@example.invalid/artifact";
        send.send(Err(sensitive.into())).unwrap();
        let (result, entries) = record_test_logs(|| {
            run_service_logged(false, || {
                wait_for_control_pipe(&receive, Duration::ZERO)?;
                Ok(None)
            })
        });
        assert_eq!(result.unwrap_err(), sensitive);
        assert!(entries.iter().any(|fields| fields
            .get("stage")
            .is_some_and(|stage| stage == "pipe_start")));
        assert!(!entries
            .iter()
            .flat_map(std::collections::BTreeMap::values)
            .any(|value| value.contains("private-password")));
    }

    #[test]
    fn startup_refuses_control_pipe_errors_and_requires_ready_ack() {
        let (send, receive) = mpsc::sync_channel(1);
        assert!(wait_for_control_pipe(&receive, Duration::ZERO)
            .unwrap_err()
            .contains("超时"));
        send.send(Err("同名管道已占用".into())).unwrap();
        assert_eq!(
            wait_for_control_pipe(&receive, Duration::ZERO),
            Err("同名管道已占用".into())
        );
        send.send(Ok(())).unwrap();
        assert_eq!(wait_for_control_pipe(&receive, Duration::ZERO), Ok(()));
        drop(send);
        let (result, logs) = record_test_logs(|| wait_for_control_pipe(&receive, Duration::ZERO));
        assert_eq!(
            result.unwrap_err(),
            "截图控制管道启动已中止，未收到就绪回执"
        );
        assert!(logs.iter().any(|fields| fields
            .get("stage")
            .is_some_and(|stage| stage == "pipe_ready_disconnected")));
    }

    struct HeadlessResident {
        root: PathBuf,
        worker_created: Cell<bool>,
        worker_stopped: Arc<AtomicBool>,
        resumed: Cell<bool>,
        new_control: Cell<bool>,
        new_engine: Cell<bool>,
        launch_error: Option<(&'static str, &'static str)>,
        busy: Option<&'static str>,
        upgrade: bool,
        loop_error: Option<&'static str>,
    }

    impl HeadlessResident {
        fn new(root: &std::path::Path) -> Self {
            Self {
                root: root.to_path_buf(),
                worker_created: Cell::new(false),
                worker_stopped: Arc::new(AtomicBool::new(false)),
                resumed: Cell::new(false),
                new_control: Cell::new(false),
                new_engine: Cell::new(false),
                launch_error: None,
                busy: None,
                upgrade: false,
                loop_error: None,
            }
        }
    }

    impl HeadlessResident {
        fn stage(&self, stage: &str) -> Result<(), String> {
            match self.launch_error {
                Some((failed_stage, error)) if failed_stage == stage => Err(error.into()),
                _ => Ok(()),
            }
        }
    }

    impl ResidentHost for HeadlessResident {
        fn resume_background(&self) -> Result<(), String> {
            self.stage("autostart_resume_background")?;
            self.resumed.set(true);
            Ok(())
        }

        fn enable_dpi(&self) -> Result<(), String> {
            self.stage("dpi")
        }

        fn state_root(&self) -> Result<PathBuf, String> {
            self.stage("state_root")?;
            Ok(self.root.clone())
        }

        fn program_directory(&self) -> Option<PathBuf> { Some(self.root.clone()) }

        fn register_launcher(&self, _: Option<&std::path::Path>) {}

        fn start_control(&self, _: bool, _: modules::Maintenance) -> Result<(), String> {
            self.stage("module_control")?;
            self.new_control.set(true);
            Ok(())
        }

        fn inference(
            &self,
        ) -> impl FnOnce(&std::path::Path, &mpsc::Receiver<Work>, &mpsc::Sender<Command>, &AtomicBool)
               + Send
               + 'static {
            self.worker_created.set(true);
            let stopped = self.worker_stopped.clone();
            move |root: &std::path::Path,
                  work: &mpsc::Receiver<Work>,
                  commands: &mpsc::Sender<Command>,
                  cancel: &AtomicBool| {
                inference::unconfigured_test_worker(root, work, commands, cancel);
                stopped.store(true, Ordering::Release);
            }
        }

        fn schedule(&self) -> Option<(update::Updates, mpsc::Receiver<update::ClockEvent>)> {
            None
        }

        fn start_tray(
            &self,
            _: mpsc::Sender<Command>,
            _: &Settings,
            _: bool,
            _: Option<&update::Updates>,
        ) -> Result<tray::TrayHandle, String> {
            self.stage("tray")?;
            Ok(tray::TrayHandle::dead_for_test())
        }

        fn pipe(
            &self,
        ) -> impl FnOnce(&mpsc::Sender<Command>, &mpsc::SyncSender<Result<(), String>>) + Send + 'static
        {
            let readiness = self.stage("pipe_start");
            move |_: &mpsc::Sender<Command>, ready: &mpsc::SyncSender<Result<(), String>>| {
                ready.send(readiness).unwrap();
            }
        }

        fn start_engine(&self) -> Result<(), String> {
            self.new_engine.set(true);
            self.busy.map_or(Ok(()), |error| Err(error.into()))
        }

        fn event_loop(
            &self,
            service: Rc<RefCell<Service>>,
            received: mpsc::Receiver<Command>,
        ) -> Result<(), String> {
            let loaded = received.recv_timeout(Duration::from_secs(2)).unwrap();
            {
                let mut service = service.borrow_mut();
                service.handle(loaded);
                assert_eq!(service.model, ModelState::Uninitialized);
                assert_eq!(service.model_error.as_deref(), Some("未配置共享引擎"));
                if self.upgrade {
                    service.work.send(Work::PauseKeepalive).unwrap();
                    service.exit_for_update = true;
                    service.exit_pending = Some(Instant::now() - Duration::from_secs(2));
                }
                if self.loop_error.is_some() {
                    service.diagnostic_task = Some((tracing::Span::current(), Instant::now()));
                }
            }
            if self.upgrade {
                service_timer_tick(&received, &service, &tracing::Span::none());
                // 代替窗口端消费停止回执及其退出事件循环的效果。
                assert!(matches!(
                    received.recv_timeout(Duration::from_secs(2)),
                    Ok(Command::WorkerStopped(_))
                ));
            }
            self.loop_error.map_or(Ok(()), |error| Err(error.into()))
        }
    }

    #[test]
    fn startup_pipe_rejection_prevents_model_load_but_engine_error_keeps_service_responsive(
    ) -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let rejected = HeadlessResident {
            launch_error: Some(("pipe_start", "管道所有者无效")),
            ..HeadlessResident::new(temp.path())
        };
        let result = run_resident_with(false, None, [], &rejected);
        assert_eq!(result.unwrap_err(), "管道所有者无效");
        assert!(!rejected.new_engine.get());
        assert!(!rejected.resumed.get(), "手动启动不得解除退出保护");
        assert!(
            !rejected.worker_created.get(),
            "控制管道未被确认之前不能创建会自动保活的推理线程"
        );
        let optional_engine = HeadlessResident {
            busy: Some("引擎控制失败"),
            ..HeadlessResident::new(temp.path())
        };
        assert!(matches!(
            run_resident_with(false, None, [], &optional_engine),
            Ok(None)
        ));
        assert!(optional_engine.new_engine.get());
        Ok(())
    }

    #[test]
    fn fatal_resident_initialization_errors_release_partial_startup_without_enabling_engine(
    ) -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        for (stage, reason) in [
            ("autostart_resume_background", "会话禁止重新托管"),
            ("dpi", "进程 DPI 设置失败"),
            ("state_root", "无法定位资产"),
            ("module_control", "已有统一后台控制"),
            ("tray", "系统通知区不可用"),
        ] {
            let host = HeadlessResident {
                launch_error: Some((stage, reason)),
                ..HeadlessResident::new(temp.path())
            };
            let (result, logs) = record_test_logs(|| run_resident_with(true, None, [], &host));
            assert_eq!(result.unwrap_err(), reason);
            assert!(logs
                .iter()
                .any(|record| record.get("stage").is_some_and(|actual| actual == stage)));
            assert!(!host.new_engine.get(), "失败的常驻启动不得启动引擎");
            assert!(!host.worker_created.get());
        }
        Ok(())
    }

    #[test]
    fn confirmed_update_shutdown_drains_inference_thread_before_returning() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let host = HeadlessResident {
            upgrade: true,
            ..HeadlessResident::new(temp.path())
        };
        assert!(matches!(
            run_resident_with(false, None, [], &host),
            Ok(None)
        ));
        assert!(host.worker_stopped.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn fatal_ui_error_records_terminal_task_and_original_failure_without_reporting_success(
    ) -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let host = HeadlessResident {
            loop_error: Some("界面事件循环不可用"),
            ..HeadlessResident::new(temp.path())
        };
        let (result, logs) = record_test_logs(|| {
            run_service_logged(false, || run_resident_with(false, None, [], &host))
        });
        assert_eq!(result.unwrap_err(), "界面事件循环不可用");
        for (field, value) in [
            ("stage", "event_loop_exit"),
            ("stage", "event_loop"),
            ("event", "ocr_service_failed"),
        ] {
            assert!(logs
                .iter()
                .any(|entry| entry.get(field).is_some_and(|field| field == value)));
        }
        assert!(!logs.iter().any(|entry| entry
            .get("event")
            .is_some_and(|event| event == "ocr_service_stopped")));
        Ok(())
    }

    #[test]
    fn login_promotion_reuses_host_and_releases_previous_exit_block() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let host = HeadlessResident::new(temp.path());
        let maintenance = modules::Maintenance::default();
        assert!(matches!(
            run_resident_with(true, Some(maintenance.clone()), [], &host),
            Ok(None)
        ));
        assert!(host.resumed.get());
        assert!(!host.new_control.get());
        assert!(!host.new_engine.get());
        let slot = maintenance.lock().unwrap();
        let (reply, _) = mpsc::sync_channel(1);
        assert!(
            slot.as_ref()
                .unwrap()
                .send(Command::MaintenanceHandoff(PathBuf::new(), reply))
                .is_err(),
            "退出后不能继续接单"
        );
        Ok(())
    }

    #[test]
    fn timer_drains_terminal_receipts_before_sending_stop() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(temp.path());
        service.phase = ActivityPhase::Copying;
        service.model = ModelState::Ready;
        service.exit_pending = Some(Instant::now());
        service.copy_jobs.insert(7);
        let state = Arc::new(Mutex::new(CopyState::Published));
        service.copy_task = Some(CopyTask {
            generation: 7,
            max_image_bytes: 1024,
            sequence: 0,
            state: state.clone(),
        });
        let (send, receive) = mpsc::channel();
        send.send(Command::CopyFinished(6, Ok(100))).unwrap();
        let service = Rc::new(RefCell::new(service));
        service_timer_tick(&receive, &service, &tracing::Span::none());
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        send.send(Command::CopyFinished(7, Ok(128))).unwrap();
        service_timer_tick(&receive, &service, &tracing::Span::none());
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        assert_eq!(*state.lock().unwrap(), CopyState::Published);
        Ok(())
    }
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
