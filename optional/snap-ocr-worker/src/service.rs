//! 当前用户会话后台 OCR 服务：管道/托盘/热键独立于 JchTools 主窗口。
//! 统一后台随主包交付，识别由共享 Xberg 代理承接（XB-20～XB-25）；
//! 截图、裁剪与识别结果只在内存与剪贴板；正式安装另保存更新调度。

mod autostart;
mod clipboard;
mod inference;
mod protocol;
mod settings;
mod settings_flow;
mod tasks;
mod tray;
mod update;
mod windows_ui;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use jchtools_foundation::app_exit::ExitGuard;
mod modules;
use serde_json::Value;

use autostart::AutostartValue;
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
    UpdateShutdownChecked {
        start: bool,
        result: Result<Option<ExitGuard>, String>,
        response: mpsc::SyncSender<Value>,
    },
    Maintenance(mpsc::SyncSender<Result<(), String>>),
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
    /// 等待托盘回执超过提示时限；恢复操作仍须保留通道等待明确终态。
    HotkeyReceiptTimedOut,
    CopyHotkeyReplaced(Result<(), String>),
    CopyHotkeyReceiptTimedOut,
}

/// 等待托盘迟到回执的热键上下文（S8-01）。
enum PendingHotkey {
    /// 主保存流程在等「注册新热键」的回执：Ok 继续完成保存（开机启动 +
    /// 设置文件，与同步路径同一收尾语义）；Err 上报失败（托盘 Replace 的
    /// 失败路径不改托盘状态，旧键仍生效，无需回滚）。
    Saving {
        hotkey: String,
        old_hotkey: String,
        old_autostart: AutostartValue,
        autostart: bool,
    },
    /// 回滚路径在等「恢复旧热键」的回执：Ok 即完成；Err 把内存值纠正回
    /// 实际仍生效的新键。
    Restoring { new_hotkey: String },
}

enum PendingCopyHotkey {
    Saving {
        hotkey: String,
        old_hotkey: String,
        max_image_bytes: usize,
    },
    Restoring {
        new_hotkey: String,
    },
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
    force_exit_in_progress: bool,
    exit_for_update: bool,
    exit_stop_sent: bool,
    stop_retry_needed: bool,
    pending_hotkey: Option<PendingHotkey>,
    pending_copy_hotkey: Option<PendingCopyHotkey>,
    copy_settings_error: Option<String>,
    gui_tasks: std::collections::HashMap<u32, bool>,
}

fn selection_cancel_is_current(
    cancel: &AtomicBool,
    generation_token: &AtomicU64,
    generation: u64,
) -> bool {
    generation_token.load(Ordering::Acquire) == generation && cancel.load(Ordering::Acquire)
}

/// 主窗口关闭不会调用此函数的退出；托盘退出才释放后台常驻模型。
pub fn run_service(autostart: bool) -> Result<Option<ExitGuard>, String> {
    let span = crate::logging::operation_span("snap_ocr_service", "run");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(event = "ocr_service_started", autostart, "截图后台服务启动");
    let outcome = run_service_inner(autostart);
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
    }
    let current = service.borrow();
    if let Some(window) = current.settings_window.as_ref() {
        window.set_force_exit_available(current.can_force_exit());
    }
}

fn run_service_inner(autostart: bool) -> Result<Option<ExitGuard>, String> {
    let Some(instance) =
        protocol::claim_instance().map_err(|error| service_failure(error, "claim_instance"))?
    else {
        let request = if autostart { "login" } else { "resident" };
        return jchtools_foundation::app_exit::ControlEndpoint::Background
            .request(request)
            .map(|_| None);
    };
    run_resident(autostart, instance, None)
}

/// 独立 CLI 不初始化托盘、热键和调度；常驻入口可以接管现有引擎。
pub fn run_temporary() -> Result<Option<ExitGuard>, String> {
    use std::sync::atomic::AtomicU8;
    let Some(instance) = protocol::claim_instance()
        .map_err(|error| service_failure(error, "temporary_claim_instance"))?
    else {
        return Ok(None);
    };
    let mode = Arc::new(AtomicU8::new(modules::TEMPORARY));
    let maintenance = modules::Maintenance::default();
    modules::listen(Arc::clone(&mode), maintenance.clone())
        .map_err(|error| service_failure(error, "temporary_control_listener"))?;
    crate::xberg_runtime::start_in_host()
        .map_err(|error| service_failure(error, "temporary_engine_host"))?;
    let grace = Instant::now() + Duration::from_secs(3);
    loop {
        let current = mode.load(Ordering::Acquire);
        if matches!(current, modules::AUTOSTART | modules::MANUAL) {
            return run_resident(current == modules::AUTOSTART, instance, Some(maintenance));
        }
        if Instant::now() >= grace
            && mode
                .compare_exchange(
                    modules::TEMPORARY,
                    modules::RETIRING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            if crate::xberg_runtime::retire_idle_host()? {
                return Ok(None);
            }
            mode.store(modules::TEMPORARY, Ordering::Release);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_resident(
    autostart: bool,
    _instance: protocol::InstanceGuard,
    maintenance: Option<modules::Maintenance>,
) -> Result<Option<ExitGuard>, String> {
    #[cfg(feature = "perf-tracing")]
    let startup = tracing::info_span!(target: "perf", "screenshot_resident_startup");
    #[cfg(feature = "perf-tracing")]
    let startup_entered = startup.enter();
    // 登录自启代表新一轮用户登录；只有取得单实例后才解除上次退出抑制。
    // 普通启动与后台保活必须继续尊重用户在本会话内的明确退出。
    if autostart {
        crate::xberg_runtime::resume_background()
            .map_err(|error| service_failure(error, "autostart_resume_background"))?;
    }
    // F37：测试在任何托盘、热键或桌面窗口创建前观察真实启动许可。
    #[cfg(test)]
    if tests::REVIEW_F37_STARTUP_CHECKPOINT.with(std::cell::Cell::get) {
        return Err("review_f37 startup checkpoint".into());
    }
    crate::capture_win::enable_per_monitor_v2().map_err(|error| service_failure(error, "dpi"))?;
    let root = root().map_err(|error| service_failure(error, "state_root"))?;
    let mut settings = Settings::load(&root);
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--main-exe") {
        if let Some(path) = args
            .get(index + 1)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
        {
            save_launcher(&root, &path).map_err(|error| service_failure(error, "save_launcher"))?;
            settings.main_exe = Some(path);
        }
    }
    // S9-11：截图期间隐藏主程序窗口改按完整进程路径比对（basename 撞名的
    // 其他实例不隐藏），登记当前已知的主程序路径。
    crate::capture_win::register_main_exe(settings.main_exe.as_deref());
    let (tx, rx) = mpsc::channel::<Command>();
    let hosted_engine = maintenance.is_some();
    let maintenance = maintenance.unwrap_or_default();
    *maintenance.lock().map_err(|_| "后台维护入口状态异常")? = Some(tx.clone());
    if !hosted_engine {
        modules::listen(
            Arc::new(std::sync::atomic::AtomicU8::new(modules::MANUAL)),
            maintenance,
        )
        .map_err(|error| service_failure(error, "module_control"))?;
    }
    let (work_tx, work_rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_events = tx.clone();
    let worker_cancel = cancel.clone();
    let worker_root = root.clone();
    // 常驻线程只继承诊断上下文，不能持有启动 span 至服务退出。
    #[cfg(feature = "perf-tracing")]
    drop(startup_entered);
    let worker_span = tracing::Span::current();
    let worker_thread = std::thread::spawn(move || {
        let _entered = worker_span.enter();
        worker(&worker_root, &work_rx, &worker_events, &worker_cancel);
    });
    let (updates, clock_events) = update::Updates::new().unzip();
    let tray = tray::start(
        tx.clone(),
        settings.hotkey.clone(),
        settings.copy_hotkey.clone(),
        autostart,
        updates.as_ref().map(update::Updates::clock),
    )
    .map_err(|error| service_failure(error, "tray"))?;
    let mut service = Service {
        root,
        settings,
        tray,
        updates,
        commands: tx.clone(),
        self_weak: std::rc::Weak::new(),
        work: work_tx,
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
        force_exit_in_progress: false,
        exit_for_update: false,
        exit_stop_sent: false,
        stop_retry_needed: false,
        pending_hotkey: None,
        pending_copy_hotkey: None,
        copy_settings_error: None,
        gui_tasks: std::collections::HashMap::new(),
    };
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let ipc = tx.clone();
    let pipe_span = tracing::Span::current();
    std::thread::spawn(move || {
        let _entered = pipe_span.enter();
        protocol::serve(&ipc, &ready_tx);
    });
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| service_failure("截图控制管道启动超时".to_string(), "pipe_ready_timeout"))?
        .map_err(|error| service_failure(error, "pipe_start"))?;
    if let (Some(updates), Some(events)) = (&service.updates, clock_events) {
        updates.start(events);
    }
    if !hosted_engine {
        if let Err(error) = crate::xberg_runtime::start_in_host() {
            tracing::warn!(%error, "共享引擎控制未就绪；保留托盘和图片复制");
        }
    }
    service.begin_model_load();
    #[cfg(feature = "perf-tracing")]
    tracing::info!(target: "perf", event = "screenshot_service_ready", result = "success");
    tracing::info!(event = "ocr_service_ready", "截图后台服务已就绪");
    let service = std::rc::Rc::new(std::cell::RefCell::new(service));
    service.borrow_mut().self_weak = std::rc::Rc::downgrade(&service);
    let timer = slint::Timer::default();
    {
        let service = service.clone();
        let timer_span = tracing::Span::current();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || service_timer_tick(&rx, &service, &timer_span),
        );
    }
    #[cfg(feature = "perf-tracing")]
    {
        drop(startup);
    }
    // 无可见窗时仍继续驻留：只由托盘「退出」显式退出。
    let outcome = slint::run_event_loop_until_quit()
        .map_err(|_| service_failure("截图服务窗口事件循环失败".to_string(), "event_loop"));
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

#[cfg(all(test, feature = "test-hooks"))]
#[path = "../../../tests/common/engine_session.rs"]
mod engine_session;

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
