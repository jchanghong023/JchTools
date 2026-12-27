//! GUI 组装层：Slint 界面的状态、回调整体在此实现；`main.rs` 只是薄壳入口。
//! 同步回调集中在 `wire_sync`。
use crate::registry;
use anyhow::Result;
use jchtools_assets::snap_ocr_assets;
use jchtools_directory_organizer::engine as organizer_engine;
use jchtools_file_core::{
    config::{Config, DeleteChoice},
    control::{self, Context, Control, Event, PlanSnapshot},
    db::Database,
    model::{bytes, ActionKind, Summary},
};
use jchtools_foundation::xberg_settings;
use jchtools_git_tools::git_tools::{self, GitShared, BACKOFF_UNIT};
use jchtools_markdown::markdown::{self, FormatGroup};
use jchtools_md_tools::md_tools;
use jchtools_recursive_extract::engine as extract_engine;
use jchtools_foundation::tool_catalog::Tool;
use jchtools_ui::{AppWindow, FailRow, PageKey, PlanRow, RuleRow, ToolRow};
use serde::Deserialize;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
#[cfg(windows)]
use std::io::BufReader;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

// 对话框 API 不区分用户取消与系统未返回路径。
fn logged_file_dialog(
    purpose: &str,
    initial_directory: Option<&Path>,
    select: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "gui", event = "file_dialog_started", operation_id = %request_id, request_id = %request_id, attempt = 1, purpose, initial_directory = ?initial_directory, "打开文件选择对话框");
    let result = select();
    match &result {
        Some(path) => {
            tracing::info!(component = "gui", event = "file_dialog_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, path = %path.display(), "对话框已返回路径")
        }
        None => {
            tracing::info!(component = "gui", event = "file_dialog_cancelled", operation_id = %request_id, request_id = %request_id, attempt = 1, "对话框已取消或未返回路径")
        }
    }
    result
}

// 拆分自本文件的子模块：装配层按内聚边界分置，彼此经 `use super::*` 互访。
#[cfg(windows)]
mod app_exit;
mod center_win;
mod codeagent;
mod codeagent_sharing;
mod convert;
mod cross_clipboard;
mod fail_list;
#[cfg(windows)]
mod file_server;
mod md_git;
mod meeting;
mod plan;
#[cfg(windows)]
mod proxy_management;
#[cfg(windows)]
mod red_zone_clipboard;
mod rules;
mod run;
mod scheduled_tasks;
mod settings;
mod snap_ocr;
mod system_pressure;
mod task_flow;
mod theme;
mod ui_pump;
mod ui_pump_events;
mod ui_pump_events_extract;
mod ui_pump_events_git;
mod ui_pump_events_md;
mod ui_pump_events_plan;
mod ui_pump_events_runtime;
mod ui_pump_events_settings;
mod ui_state;
mod update;
#[cfg(windows)]
mod visual_transfer;
mod welink_forwarding;
mod wiring;
use center_win::{center_window, pointer_position, system_dark};
use codeagent::{apply_codeagent_messages, wire_codeagent, CodeAgentObserver};
use convert::{launch_markdown_conversion, start_markdown_readiness, wire_markdown_converter};
use fail_list::{request_fail_page, reset_fail_list, FailChannelMsg, FAIL_REFRESH_MIN};
use md_git::{confirm_md_override, wire_md_git};
use plan::{
    apply_plan_readiness, count_selected_pending, invalid_number_error, load_plan_state,
    organizer_summary, patch_plan_row, plan_page_event_accepted, plan_row_state,
    retain_invalid_number, rule_error_status, rule_validation_error, PlanQuery,
};
use rules::{changed, hint_for, parse_capacity, patch_rule_row, refresh, sync_rules};
use run::run_gui;
use scheduled_tasks::wire_scheduled_tasks;
use settings::wire_settings;
use snap_ocr::{snap_pipe_request, start_snap_readiness, wire_snap_ocr};
use system_pressure::wire_system_pressure;
use task_flow::{
    extract_confirm_text, normalize_output_name, parse_size_bytes, pick_directory, show_error,
    start_extract, start_task,
};
use ui_pump::{apply_summary, UiPump};
use ui_state::{
    apply_idle_directory_messages, apply_theme, gui_activity_in_flight, invalidate,
    invalidate_idle_directory, log_panel_text, log_panel_visible, push_event_log,
    refresh_scope_notice, reload_after_failed, reset_tool_list, sync_ready_after_directory,
};
use wiring::{wire_sync, wire_task_lifecycle};

#[cfg(windows)]
use self::app_exit::foreground_stopping as exit_stopping;
#[cfg(windows)]
use jchtools_foundation::app_exit::paused as exit_paused;

#[cfg(not(windows))]
fn exit_paused() -> bool {
    false
}

#[cfg(not(windows))]
fn exit_stopping() -> bool {
    false
}

// 隔离业务 UT：不创建窗口、不驱动 Slint 回调，只断言无窗口依赖的纯逻辑与临时库查询。
#[cfg(test)]
mod ut_isolated;

#[cfg(test)]
mod model_fixture;

/// OCR 命令由单个后台线程串行执行；心跳和主动操作共享同一连接语义。
enum SnapCommand {
    Ensure,
    #[cfg(windows)]
    Observe(Result<(), String>),
    Request(serde_json::Value),
    ReadBackCopySettings,
}

enum SnapMessage {
    Readiness(u64, Result<(), String>),
    Progress(u64, String),
    Initialized(u64, Result<(), String>),
    Service(Result<serde_json::Value, String>, SnapRequestKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapRequestKind {
    Background,
    Requested,
    CopySave,
}

/// 当前运行中的任务种类：实时指标与进度口径随工具区分（U-03/U-12）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum RuntimeMode {
    #[default]
    Organizer,
    Extract,
    Md,
    Git,
    MarkdownConverter,
}

/// 规则的界面层级：basic 常显，advanced 只在「显示高级选项」打开时出现。
#[derive(Clone, Copy, PartialEq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Tier {
    #[default]
    Basic,
    Advanced,
}

/// rules.json 未写 tools 时的兜底：两类工具都显示（全部行都显式标注，兜底仅防手误）。
fn default_tools() -> Vec<String> {
    vec!["extract".into(), "organizer".into()]
}

#[derive(Default)]
struct ConvertCounts {
    scanning: Option<(bool, usize)>,
    fast: usize,
    file_deadline: Option<Instant>,
    total: Option<usize>,
    completed: usize,
    success: usize,
    partial: usize,
    failed: usize,
    skipped: usize,
}

impl ConvertCounts {
    fn progress(&self) -> f32 {
        let Some(total) = self.total else {
            return -1.0;
        };
        if total == 0 {
            return 1.0;
        }
        // 显示用途按完整计数求比例，避免大批次经窄整数饱和后失真。
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let progress = (self.completed as f64 / total as f64).clamp(0.0, 1.0) as f32;
        progress
    }

    fn note(&self) -> String {
        self.total.map_or_else(
            || "正在扫描".to_string(),
            |total| format!("{} / {total}", self.completed),
        )
    }
}

struct IdleDirectoryRequest {
    generation: u64,
    directory: String,
    tool: Tool,
}

struct IdleDirectoryMessage {
    request: IdleDirectoryRequest,
    exists: bool,
}

/// 每个窗口最多一个目录 probe worker；编辑只覆盖尚未开始的最新请求。
#[derive(Default)]
struct IdleDirectoryQueue {
    pending: Option<IdleDirectoryRequest>,
    running: bool,
}

struct State {
    config: Config,
    asset_checks: settings::AssetChecks,
    /// 附录 D：不能表示为配置数字的编辑草稿，保留到用户修正；不得以旧值执行。
    invalid_rule_inputs: HashMap<String, String>,
    section: String,
    task: Option<PathBuf>,
    control: Option<Arc<Control>>,
    logs: VecDeque<String>,
    /// 转 Markdown 专用日志；转换任务切换到旧工具时不会污染旧工具日志。
    convert_logs: VecDeque<String>,
    page: usize,
    page_starts: Vec<i64>,
    started: Instant,
    close_after: bool,
    pending_selection: usize,
    /// 勾选落库后的依赖重算仍在途；完成前不得确认执行旧计划。
    plan_recompute_inflight: usize,
    /// 依赖重算失败后须重新分析，不能以旧计划继续执行。
    plan_recompute_failed: bool,
    applying: bool,
    /// 递归解压运行中：解压不写整理流程的 read_bytes/completed 计数器，实时指标与
    /// 进度说明必须走单独口径，否则解压期间会显示恒为 0 的整理指标（U-03）。
    extracting: bool,
    planned: u64,
    plan_filter: Option<String>,
    /// 当前选择批次重算后的页面尚未成功呈现；独立快照不能越过此门禁。
    plan_page_pending: bool,
    /// 「显示高级选项」开关：只影响显示，不落盘、不改变任何默认值
    show_advanced: bool,
    /// 当前工具：切工具时同步重置规则分区（P-02 两工具各自只显示相关分区，R-01）。
    tool: Tool,
    tool_history: HashMap<&'static str, wiring::ToolHistory>,
    file_tool_drafts: [Option<wiring::FileToolDraft>; 2],
    organizer_draft_revision: u64,
    organizer_analysis_revision: u64,
    organizer_task_revision: u64,
    /// 当前任务的运行口径（U-03/U-12）：MD/Git 不写整理流程的计数器与文案。
    runtime: RuntimeMode,
    /// MD 整理：等待覆盖确认的挂起操作（M-07/M-11）。
    md_pending: Option<md_git::MdConfirmation>,
    /// Git 工具：运行中任务的共享进度（G-13），由事件泵轮询上屏。
    git_shared: Option<Arc<GitShared>>,
    /// 转 Markdown：独立取消信号；不复用目录整理/解压的控制器。
    convert_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 转 Markdown：当前正在处理的文件相对路径（T-22 实时指标的当前文件口径）；
    /// 空 = 尚未进入单文件处理（扫描/两个文件的间隙）。
    convert_current: String,
    /// 转 Markdown 初始化专用取消信号。
    convert_init_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 转 Markdown 当前选择的组件预检在途；预检不占用 busy，避免阻塞其它页面。
    convert_preparing: bool,
    /// 预检通过后交给真正转换 worker 的参数。
    convert_pending_options: Option<markdown::Options>,
    /// 由转换事件推进的实际完成计数，不从显示文案反向解析。
    convert_counts: ConvertCounts,
    /// 转 Markdown 组件检查代际；旧检查结果不得覆盖新初始化/检查状态。
    convert_readiness_generation: u64,
    /// 当前代就绪结果在忙碌时被丢弃；任何工具或设置操作收尾后均须补查真值。
    convert_readiness_missed: bool,
    /// 设置操作代际：启动时的旧配置读取不得覆盖之后保存的配置或错误。
    settings_generation: u64,
    /// 转 Markdown 启动前场景预检代际。
    convert_preflight_generation: u64,
    /// 截图 OCR（O 分区）：可选组件初始化的取消信号（O-06 取消/重试语义）。
    snap_init_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 截图 OCR 资产检查代际：迟到的旧检查/初始化收尾不得覆盖新状态。
    snap_generation: u64,
    /// 截图 OCR 服务监督线程的命令端（O-11：GUI 只连接/请求，窗口关闭不停止服务）。
    snap_commands: Option<mpsc::Sender<SnapCommand>>,
    snap_sender: mpsc::Sender<SnapMessage>,
    snap_receiver: RefCell<mpsc::Receiver<SnapMessage>>,
    codeagent_observer: Option<CodeAgentObserver>,
    codeagent_sharing: codeagent_sharing::SharingUi,
    /// 解压确认清点的请求代际：迟到的低代际清点事件不得刷新文案或解除门禁（X-02）。
    extract_generation: u64,
    extract_count_cancel: Option<Arc<AtomicBool>>,
    /// 计划页加载代际（跨线程）：丢弃晚到的旧 filter/page 结果。
    plan_load: Arc<PlanLoadSync>,
    /// 目录/工具变化的反馈意图保留到最新有效快照落地，不随被顶替的请求丢失。
    readiness_status_pending: Cell<bool>,
    idle_directory_generation: Cell<u64>,
    idle_directory_queue: Arc<std::sync::Mutex<IdleDirectoryQueue>>,
    idle_directory_sender: mpsc::Sender<IdleDirectoryMessage>,
    idle_directory_receiver: RefCell<mpsc::Receiver<IdleDirectoryMessage>>,
    /// U-10 失败列表：当前解压任务的任务库目录，引擎初始化后通知界面。
    extract_task: Option<PathBuf>,
    /// 失败列表分页游标（每页首项的事件 id）与请求代际（丢弃迟到的旧结果）。
    fail_page: usize,
    fail_requested_page: usize,
    fail_page_starts: Vec<i64>,
    fail_gen: u64,
    /// 失败列表专用通道：Sender 由解压/分页 worker 使用，Receiver 由事件泵排空
    /// （Event 枚举属引擎事件协议，不扩展；见 FailChannelMsg）。
    fail_sender: mpsc::Sender<FailChannelMsg>,
    fail_receiver: RefCell<mpsc::Receiver<FailChannelMsg>>,
}

impl State {
    /// 「取消全部共享工作」的统一入口：不同 GUI 阶段可并行（例如旧工具任务与
    /// 字体初始化），取消/关窗必须独立请求所有取消信号停止，截图服务本身不受
    /// 影响。新增可取消阶段时只扩展此处，各调用点自动同步，不会漏掉任一阶段。
    fn cancel_all_running(&self) {
        if let Some(control) = &self.control {
            control.cancel();
        }
        if let Some(cancel) = &self.convert_cancel {
            cancel.store(true, Ordering::Release);
        }
        if let Some(cancel) = &self.convert_init_cancel {
            cancel.store(true, Ordering::Release);
        }
        // O-06/O-16：取消进行中的截图 OCR 初始化；已启动的服务独立存活，
        // 不随窗口关闭停止。
        if let Some(cancel) = &self.snap_init_cancel {
            cancel.store(true, Ordering::Release);
        }
    }
}

/// 计划页/就绪快照的请求代际：worker 完成后按事件自带代际与当前视图比较，
/// 界面只应用「仍是最新代际」的结果。两个计数器分开：页面与就绪快照是两类独立请求
/// （切工具/目录编辑只重算就绪，不重载页面），互不顶掉对方的结果。
#[derive(Default)]
struct PlanLoadSync {
    /// 最新计划页请求的代际（每次页面加载递增）
    page: AtomicU64,
    /// 最新就绪快照请求的代际（页面请求也带回快照，因此同样递增）
    state: AtomicU64,
}

thread_local! {
    /// 事件循环线程上登记的「立即排空事件通道」钩子（见 `wake_event_loop`）。
    /// worker 线程无法直接触碰界面状态（`Rc<RefCell<State>>` 与 `Weak<AppWindow>` 都不是
    /// `Send`），因此唤醒经由 `slint::invoke_from_event_loop` post 一个空闭包，再由本钩子在
    /// 事件循环线程上排空。钩子只在事件循环线程登记，其它线程看到 `None`，`Rc` 不跨线程。
    static EVENT_LOOP_DRAIN: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// 合并同一轮结果通知；先解除合并再排空，期间的新消息仍可唤醒下一轮。
fn wake_event_loop() {
    static QUEUED: AtomicBool = AtomicBool::new(false);
    request_wake(&QUEUED, || {
        slint::invoke_from_event_loop(|| drain_events(&QUEUED)).is_ok()
    });
}

fn request_wake(queued: &AtomicBool, submit: impl FnOnce() -> bool) {
    if !queued.swap(true, Ordering::AcqRel) && !submit() {
        queued.store(false, Ordering::Release);
    }
}

fn drain_events(queued: &AtomicBool) {
    queued.store(false, Ordering::Release);
    // 先取出钩子再调用：钩子自身会触发新的界面刷新，避免重复借用同一个 RefCell。
    let drain = EVENT_LOOP_DRAIN.with(|slot| slot.borrow().clone());
    if let Some(drain) = drain {
        drain();
    }
}

/// 结果事件回传句柄：事件通道 + 事件循环唤醒。
/// 引擎侧（`Context.events`）只接受裸通道、内部实时事件（状态/日志）按既有轮询上屏；
/// 界面自己的 worker 用本句柄回传结果，发送成功即唤醒事件循环，结果上屏不再受轮询周期限制。
#[derive(Clone)]
struct EventSender {
    channel: control::EventSender,
    ui_thread: std::thread::ThreadId,
}

impl EventSender {
    fn new(channel: control::EventSender) -> Self {
        Self {
            channel,
            ui_thread: std::thread::current().id(),
        }
    }
    /// 通道句柄：交给引擎的 `Context.events`（界面不接管引擎事件的唤醒节奏）。
    fn channel(&self) -> control::EventSender {
        self.channel.clone()
    }
    /// 回传结果事件并立即唤醒事件循环；接收端已退出时返回 Err（调用方按既有口径忽略）。
    /// 仅错误负载装箱：事件本身最大 300+ 字节，裸 `SendError<Event>` 会让每个 `Result` 都变胖。
    fn send(&self, event: Event) -> Result<(), mpsc::SendError<Box<Event>>> {
        self.send_with_wake(event, wake_event_loop)
    }

    fn send_with_wake(
        &self,
        event: Event,
        wake: impl Fn() + Copy + Send + 'static,
    ) -> Result<(), mpsc::SendError<Box<Event>>> {
        match self.channel.try_send(event) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Disconnected(event)) => return Err(mpsc::SendError(event)),
            Err(mpsc::TrySendError::Full(event)) => {
                wake();
                if std::thread::current().id() == self.ui_thread {
                    // 只有界面回调转后台可靠投递；worker 自身背压，避免事件洪峰扩张线程。
                    let channel = self.channel.clone();
                    std::thread::spawn(move || {
                        let _ = channel.send(*event);
                        wake();
                    });
                } else {
                    self.channel.send(*event)?;
                }
            }
        }
        wake();
        Ok(())
    }
}

struct WindowDrag {
    origin: (f64, f64),
    press: (f64, f64),
    restoring: bool,
}

/// 性能构建的主程序入口：保留 main 到日志初始化前的耗时。
#[cfg(feature = "perf-tracing")]
pub fn run_with_startup_clock(started: Instant) -> Result<()> {
    run_with_startup(|_| (), started)
}

fn run_with_startup(
    hook: impl FnOnce(&AppWindow) + 'static,
    #[cfg(feature = "perf-tracing")] startup_started: Instant,
) -> Result<()> {
    launch_gui(
        || jchtools_foundation::logging::init_gui(None),
        || {
            #[cfg(windows)]
            {
                if !cfg!(test) {
                    use jchtools_foundation::app_exit::{exiting, maintenance, ControlEndpoint};
                    return claim_or_forward(
                        || {
                            if exiting()? {
                                return Ok(true);
                            }
                            if let Err(error) = maintenance::require_install_ready() {
                                tracing::warn!(event = "gui_launch_skipped", stage = "install_readiness",
                                    reason = %jchtools_foundation::logging::safe_error(&error));
                                return Ok(true);
                            }
                            Ok(false)
                        },
                        || ControlEndpoint::Foreground.claim(),
                        || run::activation_message(std::env::args_os().skip(1)),
                        forward_foreground,
                    )
                    .map(|listener| listener.map(Some))
                    .map_err(anyhow::Error::msg);
                }
                Ok(Some(None))
            }
            #[cfg(not(windows))]
            Ok(Some(()))
        },
        std::env::args_os().skip(1),
        jchtools_assets::app_update::accept_activation,
        |activation, resources| {
            #[cfg(not(windows))]
            let _ = activation;
            run_gui(
                hook,
                resources.diagnostic,
                #[cfg(windows)]
                activation,
                #[cfg(feature = "perf-tracing")]
                &resources.startup,
            )
        },
        #[cfg(feature = "perf-tracing")]
        startup_started,
    )
}

fn log_gui_session(
    run: impl FnOnce() -> Result<()>,
    #[cfg(feature = "perf-tracing")] startup: &run::StartupPerf,
) -> Result<()> {
    let started = Instant::now();
    tracing::info!(event = "gui_started", "主界面启动");
    let result = run();
    #[cfg(feature = "perf-tracing")]
    startup.finish(
        if result.is_err() {
            "failed"
        } else {
            "interrupted"
        },
        startup.stage.get(),
    );
    if result.is_ok() {
        tracing::info!(
            event = "gui_completed",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "主界面已关闭"
        );
    } else {
        tracing::error!(
            event = "gui_failed",
            stage = "startup_or_event_loop",
            error_type = "gui_runtime",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "主界面启动或事件循环失败"
        );
    }
    result
}

struct StartupResources<D> {
    diagnostic: Option<std::rc::Weak<D>>,
    #[cfg(feature = "perf-tracing")]
    startup: Rc<run::StartupPerf>,
}

fn launch_gui<D, T, I: Iterator<Item = std::ffi::OsString>>(
    initialize_log: impl FnOnce() -> Option<D>,
    claim: impl FnOnce() -> Result<Option<T>>,
    args: I,
    accept_update: impl FnOnce(I) -> bool,
    run: impl FnOnce(T, StartupResources<D>) -> Result<()>,
    #[cfg(feature = "perf-tracing")] startup_started: Instant,
) -> Result<()> {
    // P-10：及早捕获窗口创建错误，文件锁和保留清理不在界面线程执行。
    let diagnostic = initialize_log().map(Rc::new);
    let span = jchtools_foundation::logging::operation_span("gui", "run");
    let _entered = span.enter();
    let Some(activation) = claim()? else {
        return Ok(());
    };
    if !startup_activation_allowed(args, accept_update) {
        return Ok(());
    }
    let resources = StartupResources {
        diagnostic: diagnostic.as_ref().map(Rc::downgrade),
        #[cfg(feature = "perf-tracing")]
        startup: Rc::new(run::StartupPerf::new(startup_started, span.clone())),
    };
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "gui_startup_stage_finished",
        stage = "main_to_logging_ready",
        elapsed_ms = startup_started.elapsed().as_secs_f64() * 1000.0,
        available = diagnostic.is_some(),
    );
    #[cfg(feature = "perf-tracing")]
    let startup = resources.startup.clone();
    log_gui_session(
        || run(activation, resources),
        #[cfg(feature = "perf-tracing")]
        &startup,
    )
}

/// 默认入口：无额外装配钩子。
pub fn run() -> Result<()> {
    run_with_startup(
        |_| (),
        #[cfg(feature = "perf-tracing")]
        Instant::now(),
    )
}

#[cfg(windows)]
fn claim_or_forward<T>(
    mut denied: impl FnMut() -> Result<bool, String>,
    mut claim: impl FnMut() -> Result<Option<T>, String>,
    activation: impl FnOnce() -> Option<String>,
    forward: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<Option<T>, String> {
    if denied()? {
        return Ok(None);
    }
    if let Some(listener) = claim()? {
        return Ok(Some(listener));
    }
    let Some(message) = activation() else { return Ok(None) };
    match forward(&message) {
        Ok(true) => Ok(None),
        Ok(false) if !message.starts_with("update:") => {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !denied()? {
                if let Some(listener) = claim()? {
                    return Ok(Some(listener));
                }
                if Instant::now() >= deadline {
                    return Err("主窗口暂时没有响应，请稍后重试".into());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(None)
        }
        Ok(false) => Ok(None),
        Err(error) if message.starts_with("update:") => {
            tracing::warn!(event = "update_notification_not_forwarded",
                reason = %jchtools_foundation::logging::safe_error(&error));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn forward_foreground(message: &str) -> Result<bool, String> {
    use jchtools_foundation::{
        app_exit::ControlEndpoint::Foreground,
        background_runtime::{FOREGROUND_CLOSED, FOREGROUND_STATUS_REQUEST},
    };
    let timeout = Duration::from_secs(1);
    match Foreground.request_if_present(message, timeout) {
        Ok(Some(reply)) => Ok(reply != FOREGROUND_CLOSED),
        Ok(None) => Ok(false),
        Err(error) => {
            match Foreground.request_if_present(FOREGROUND_STATUS_REQUEST, timeout) {
                Ok(None) => Ok(false),
                Ok(Some(reply)) if reply == FOREGROUND_CLOSED => Ok(false),
                _ => Err(error),
            }
        }
    }
}

fn startup_activation_allowed<I: Iterator<Item = std::ffi::OsString>>(
    mut args: I,
    accept_update: impl FnOnce(I) -> bool,
) -> bool {
    args.next().as_deref() != Some(std::ffi::OsStr::new("--update-activation"))
        || accept_update(args)
}

fn snap_attach_main_exe(ping_response: serde_json::Value) -> Result<serde_json::Value, String> {
    attach_main_exe(ping_response, std::env::current_exe, snap_pipe_request)
}

fn attach_main_exe(
    ping_response: serde_json::Value,
    main_exe: impl FnOnce() -> std::io::Result<PathBuf>,
    request: impl FnOnce(&serde_json::Value) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    if ping_response["ok"] != true {
        return Err(ping_response["error"]
            .as_str()
            .unwrap_or("截图服务心跳失败")
            .to_owned());
    }
    if !jchtools_foundation::app_identity::background_supports(&ping_response) {
        return Err(
            "当前后台协议不兼容，请退出旧版或完成安装维护；未启动第二个引擎".into(),
        );
    }
    let path = main_exe().map_err(|error| format!("无法定位主程序：{error}"))?;
    let response = request(&serde_json::json!({
        "command": "attach-main-exe",
        "path": path,
    }))?;
    if response["ok"] != true {
        return Err(response["error"]
            .as_str()
            .unwrap_or("截图服务更新主程序路径失败")
            .to_owned());
    }
    Ok(ping_response)
}

fn validate_snap_capabilities(
    output: &jchtools_file_core::process::CapturedOutput,
    request_id: impl std::fmt::Display,
) -> Result<(), String> {
    let capabilities: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_default();
    tracing::info!(component = "snap_supervisor", event = "snap_capabilities_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, exit_code = ?output.status.code(), stdout_bytes = output.stdout.len(), stdout_truncated = output.stdout_truncated, shared_xberg_protocol = ?capabilities["shared_xberg_protocol"].as_u64(), background_service_protocol = ?capabilities["background_service_protocol"].as_u64(), "截图服务能力检查完成");
    if !output.status.success()
        || output.stdout_truncated
        || !jchtools_foundation::app_identity::background_supports(&capabilities)
    {
        tracing::error!(component = "snap_supervisor", event = "snap_capabilities_rejected", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "validation", "截图服务能力不兼容");
        return Err(
            "随包后台协议不兼容，请修复安装；不会启动旧版独占引擎".into(),
        );
    }
    Ok(())
}

#[cfg(windows)]
fn activate_background() -> Result<(), String> {
    activate_background_for(jchtools_foundation::background_runtime::ACTIVATE_REQUEST)
}

#[cfg(windows)]
fn activate_background_for(request: &str) -> Result<(), String> {
    use jchtools_foundation::app_exit::ControlEndpoint;
    update::start_snap_background(|| {
        jchtools_xberg::xberg_runtime::background_allowed()?;
        activate_background_with(
            || ControlEndpoint::Background.request_if_present_waiting_for_retirement(
                request, Duration::from_secs(3),
            ),
            || snap_ocr::snap_service_probe(&serde_json::json!({"command":"ping"})).map(|peer| peer.is_some()),
            || launch_snap_worker(
                jchtools_xberg::xberg_runtime::background_allowed,
                snap_ocr_assets::worker_install_path,
                jchtools_file_core::process::run_with_timeout,
                std::env::current_exe,
                |command| command.spawn(),
            ).map(drop),
            || ControlEndpoint::Background.activate(request).map(drop),
        )
    })
}

#[cfg(any(windows, test))]
fn activate_background_with(
    mut existing: impl FnMut() -> Result<Option<String>, String>,
    existing_screenshot: impl FnOnce() -> Result<bool, String>,
    launch: impl FnOnce() -> Result<(), String>,
    activate: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if existing()?.is_some() {
        return Ok(());
    }
    if existing_screenshot()? {
        if existing()?.is_some() {
            return Ok(());
        }
        return Err("现有后台尚未确认支持统一控制，请退出旧版或完成安装维护".into());
    }
    launch()?;
    activate()
}

fn snap_supervisor_ensure() -> Result<serde_json::Value, String> {
    ensure_snap_connection(
        snap_ocr::snap_service_probe,
        snap_attach_main_exe,
        launch_snap_service,
    )
}

fn ensure_snap_connection(
    request: impl FnOnce(&serde_json::Value) -> Result<Option<serde_json::Value>, String>,
    attach: impl FnOnce(serde_json::Value) -> Result<serde_json::Value, String>,
    launch: impl FnOnce(&serde_json::Value) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    let ping = serde_json::json!({"command": "ping"});
    match request(&ping)? {
        Some(response) => attach(response),
        None => launch(&ping),
    }
}

fn launch_snap_service(ping: &serde_json::Value) -> Result<serde_json::Value, String> {
    update::start_snap_background(|| {
        let mut child = launch_snap_worker(
            jchtools_xberg::xberg_runtime::background_allowed,
            snap_ocr_assets::worker_install_path,
            jchtools_file_core::process::run_with_timeout,
            std::env::current_exe,
            |command| command.spawn(),
        )?;
        wait_for_snap_service(
            std::thread::sleep,
            || snap_pipe_request(ping),
            snap_attach_main_exe,
            || Ok(snap_child_exit(child.try_wait()?, &mut child.stderr)),
        )
    })
}

fn snap_child_exit(
    status: Option<std::process::ExitStatus>,
    stderr: &mut Option<impl std::io::Read>,
) -> Option<(std::process::ExitStatus, String)> {
    let status = status?;
    let mut message = String::new();
    if let Some(mut stderr) = stderr.take() {
        let _ = stderr.read_to_string(&mut message);
    }
    Some((status, message))
}

fn launch_snap_worker<C: SpawnedSnap>(
    allowed: impl Fn() -> Result<(), String>,
    locate_worker: impl FnOnce() -> Result<PathBuf, String>,
    probe: impl FnOnce(
        &mut std::process::Command,
        Duration,
    ) -> Result<jchtools_file_core::process::CapturedOutput>,
    locate_main: impl FnOnce() -> std::io::Result<PathBuf>,
    spawn: impl FnOnce(&mut std::process::Command) -> std::io::Result<C>,
) -> Result<C, String> {
    allowed()?;
    let executable = locate_worker()?;
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "snap_supervisor", event = "snap_capabilities_request", operation_id = %request_id, request_id = %request_id, attempt = 1, executable = %executable.display(), arguments = "--capabilities", timeout_ms = 10000, "检查截图服务能力");
    let mut command = std::process::Command::new(&executable);
    command.arg("--capabilities");
    let output = probe(&mut command, Duration::from_secs(10))
    .map_err(|error| {
        tracing::error!(component = "snap_supervisor", event = "snap_capabilities_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "execute", "截图服务能力检查失败");
        format!("工具箱后台能力检查失败：{error}")
    })?;
    validate_snap_capabilities(&output, &request_id)?;
    // 能力探测期间可能收到托盘退出或升级请求。
    allowed()?;
    let main_exe = locate_main().map_err(|error| format!("无法定位主程序：{error}"))?;
    tracing::info!(component = "snap_supervisor", event = "snap_service_spawn_started", operation_id = %request_id, request_id = %request_id, attempt = 1, executable = %executable.display(), main_exe = %main_exe.display(), arguments = "--service --main-exe", "启动截图服务");
    let mut command = std::process::Command::new(&executable);
    command
        .arg("--service")
        .arg("--main-exe")
        .arg(main_exe)
        .stderr(std::process::Stdio::piped());
    let child = spawn(&mut command).map_err(|error| {
        tracing::error!(
            component = "snap_supervisor",
            event = "snap_service_spawn_failed",
            operation_id = %request_id,
            request_id = %request_id,
            attempt = 1,
            stage = "spawn",
            error_type = ?error.kind(),
            error_code = ?error.raw_os_error(),
            "截图服务进程启动失败"
        );
        format!("无法启动截图服务：{error}")
    })?;
    tracing::info!(component = "snap_supervisor", event = "snap_service_spawn_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, peer_pid = child.pid(), "截图服务进程已创建，等待就绪");
    Ok(child)
}

trait SpawnedSnap {
    fn pid(&self) -> u32;
}

impl SpawnedSnap for std::process::Child {
    fn pid(&self) -> u32 {
        self.id()
    }
}

fn wait_for_snap_service(
    mut wait: impl FnMut(Duration),
    mut ping: impl FnMut() -> Result<serde_json::Value, String>,
    attach: impl FnOnce(serde_json::Value) -> Result<serde_json::Value, String>,
    mut child_exit: impl FnMut() -> std::io::Result<Option<(std::process::ExitStatus, String)>>,
) -> Result<serde_json::Value, String> {
    for _ in 0..30 {
        wait(Duration::from_millis(150));
        if let Ok(response) = ping() {
            return attach(response);
        }
        if let Some((status, message)) =
            child_exit().map_err(|error| format!("截图服务状态不可读：{error}"))?
        {
            tracing::error!(
                component = "snap_supervisor",
                event = "snap_service_start_failed",
                stage = "early_exit",
                exit_code = status.code(),
                "截图服务在就绪前退出"
            );
            let detail = message.trim();
            return Err(if detail.is_empty() {
                format!("截图服务启动失败（退出码：{status}）")
            } else {
                format!("截图服务启动失败：{detail}")
            });
        }
    }
    tracing::error!(
        component = "snap_supervisor",
        event = "snap_service_start_failed",
        stage = "wait_ready",
        error_type = "probe_exhausted",
        "截图服务启动后未响应"
    );
    Err("截图服务启动后未响应；请检查托盘及服务状态，再点击重连".into())
}

fn snap_idle_command(connected: bool) -> Option<SnapCommand> {
    // 失联不是新启动授权。显式重开或工具重连才会再次发出 Ensure。
    connected.then(|| SnapCommand::Request(serde_json::json!({"command": "get-state"})))
}

fn run_snap_command(
    command: SnapCommand,
    ensure: impl FnOnce() -> Result<serde_json::Value, String>,
    mut request: impl FnMut(&serde_json::Value) -> Result<serde_json::Value, String>,
    allowed: impl FnOnce() -> Result<(), String>,
) -> (Result<serde_json::Value, String>, SnapRequestKind) {
    use SnapRequestKind::{Background, CopySave, Requested};
    let (mut result, kind) = match command {
        SnapCommand::Ensure => (ensure(), Requested),
        #[cfg(windows)]
        SnapCommand::Observe(activation) => {
            let result = activation.and_then(|()| {
                let ping = serde_json::json!({"command": "ping"});
                wait_for_snap_service(
                    std::thread::sleep,
                    || request(&ping),
                    snap_attach_main_exe,
                    || Ok(None),
                )
            });
            (result, Background)
        }
        SnapCommand::ReadBackCopySettings => {
            let result = allowed().and_then(|()| request(&serde_json::json!({"command":"get-state"})));
            return (result, Background);
        }
        SnapCommand::Request(command) => {
            let kind = match command["command"].as_str() {
                Some("get-state") => Background,
                Some("save-copy-settings") => CopySave,
                _ => Requested,
            };
            (request(&command), kind)
        }
    };
    if result.is_err() {
        if let Err(stopped) = allowed() {
            result = Err(stopped);
        }
    }
    (result, kind)
}

fn ensure_snap_supervisor(state: &Rc<RefCell<State>>) {
    prepare_snap_supervisor(state);
    snap_send_command(state, SnapCommand::Ensure);
}

fn prepare_snap_supervisor(state: &Rc<RefCell<State>>) {
    prepare_snap_receiver(state, start_snap_supervisor);
}

fn start_snap_supervisor(receiver: mpsc::Receiver<SnapCommand>, output: mpsc::Sender<SnapMessage>) {
    #[cfg(feature = "perf-tracing")]
    let parent = Some(tracing::Span::current());
    std::thread::spawn(move || {
        supervise_snap(
            |timeout| receiver.recv_timeout(timeout),
            |command| {
                run_snap_command(
                    command,
                    snap_supervisor_ensure,
                    snap_pipe_request,
                    jchtools_xberg::xberg_runtime::background_allowed,
                )
            },
            |message| {
                if output.send(message).is_err() {
                    return false;
                }
                wake_event_loop();
                true
            },
            #[cfg(feature = "perf-tracing")]
            parent,
        );
    });
}

fn prepare_snap_receiver(
    state: &Rc<RefCell<State>>,
    start: impl FnOnce(mpsc::Receiver<SnapCommand>, mpsc::Sender<SnapMessage>),
) {
    if let Some((receiver, output)) = allocate_snap_receiver(state) {
        start(receiver, output);
    }
}

type SnapObserver = (mpsc::Receiver<SnapCommand>, mpsc::Sender<SnapMessage>);

fn allocate_snap_receiver(state: &Rc<RefCell<State>>) -> Option<SnapObserver> {
    let mut state = state.borrow_mut();
    if state.snap_commands.is_some() {
        return None;
    }
    let (sender, receiver) = mpsc::channel();
    state.snap_commands = Some(sender);
    Some((receiver, state.snap_sender.clone()))
}

fn supervise_snap(
    mut recv: impl FnMut(Duration) -> Result<SnapCommand, mpsc::RecvTimeoutError>,
    mut check: impl FnMut(SnapCommand) -> (Result<serde_json::Value, String>, SnapRequestKind),
    mut publish: impl FnMut(SnapMessage) -> bool,
    #[cfg(feature = "perf-tracing")] mut parent: Option<tracing::Span>,
) {
    let mut connected = false;
    let mut first_connection = true;
    loop {
        let command = match recv(Duration::from_millis(500)) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let Some(command) = snap_idle_command(connected) else {
                    continue;
                };
                command
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // 仅首次服务检查计入启动；常驻心跳和重连不扩大为启动生命周期。
        #[cfg(feature = "perf-tracing")]
        let first_parent = parent.take();
        #[cfg(feature = "perf-tracing")]
        let first_check = first_parent.is_some();
        #[cfg(feature = "perf-tracing")]
        let parent_guard = first_parent.as_ref().map(tracing::Span::enter);
        #[cfg(feature = "perf-tracing")]
        let check_guard = first_check.then(|| {
            tracing::info_span!(target: "perf", "gui_startup_snap_service_check").entered()
        });
        let (result, kind) = check(command);
        let copy_save_uncertain = kind == SnapRequestKind::CopySave && result.is_err();
        connected = result.is_ok();
        if connected && first_connection {
            first_connection = false;
            tracing::info!(
                component = "snap_supervisor",
                event = "snap_service_connected",
                "已连接截图后台服务"
            );
        }
        #[cfg(feature = "perf-tracing")]
        if first_check {
            tracing::info!(
                target: "perf",
                event = "gui_startup_background_checked",
                component = "snap_service",
                ok = connected,
            );
        }
        #[cfg(feature = "perf-tracing")]
        drop(check_guard);
        #[cfg(feature = "perf-tracing")]
        drop(parent_guard);
        #[cfg(feature = "perf-tracing")]
        drop(first_parent);
        if !publish(SnapMessage::Service(result, kind)) {
            break;
        }
        if copy_save_uncertain {
            let (result, kind) = check(SnapCommand::ReadBackCopySettings);
            connected = result.is_ok();
            if !publish(SnapMessage::Service(result, kind)) {
                break;
            }
        }
    }
}

fn snap_send_command(state: &Rc<RefCell<State>>, command: SnapCommand) {
    if let Some(sender) = &state.borrow().snap_commands {
        let _ = sender.send(command);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug)]
    pub(super) struct LogRecord {
        pub(super) level: tracing::Level,
        pub(super) fields: HashMap<String, String>,
    }

    struct TraceBuffer(Arc<std::sync::Mutex<Vec<LogRecord>>>);

    impl tracing::Subscriber for TraceBuffer {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            tracing::span::Id::from_u64(NEXT_ID.fetch_add(1, Ordering::Relaxed))
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(HashMap<String, String>);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.insert(field.name().into(), format!("{value:?}"));
                }
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.insert(field.name().into(), value.into());
                }
            }
            let mut fields = Fields(HashMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(LogRecord {
                level: *event.metadata().level(),
                fields: fields.0,
            });
        }
    }

    pub(super) fn record_gui_logs<T>(run: impl FnOnce() -> T) -> (T, Vec<LogRecord>) {
        let records = Arc::new(std::sync::Mutex::new(Vec::new()));
        let result = tracing::subscriber::with_default(TraceBuffer(records.clone()), run);
        let log = std::mem::take(&mut *records.lock().unwrap());
        (result, log)
    }

    #[test]
    fn gui_diagnostics_distinguish_clean_exit_from_runtime_failure() {
        for failed in [false, true] {
            let original = "事件循环不可用";
            let (result, log) = record_gui_logs(|| {
                #[cfg(feature = "perf-tracing")]
                let startup = run::StartupPerf::new(Instant::now(), tracing::Span::none());
                log_gui_session(
                    || {
                        if failed {
                            Err(anyhow::anyhow!(original))
                        } else {
                            Ok(())
                        }
                    },
                    #[cfg(feature = "perf-tracing")]
                    &startup,
                )
            });
            let lifecycle: Vec<_> = log
                .iter()
                .filter_map(|event| {
                    let kind = event.fields.get("event")?.as_str();
                    matches!(kind, "gui_started" | "gui_completed" | "gui_failed")
                        .then_some((kind, event.level))
                })
                .collect();
            if failed {
                assert_eq!(result.unwrap_err().to_string(), original);
                assert_eq!(
                    lifecycle,
                    [
                        ("gui_started", tracing::Level::INFO),
                        ("gui_failed", tracing::Level::ERROR),
                    ]
                );
            } else {
                result.unwrap();
                assert_eq!(
                    lifecycle,
                    [
                        ("gui_started", tracing::Level::INFO),
                        ("gui_completed", tracing::Level::INFO),
                    ]
                );
            }
        }
    }

    #[test]
    fn worker_exit_output_is_consumed_only_after_exit_and_displayed_on_the_startup_error() {
        let mut stderr = Some(std::io::Cursor::new("  无法访问设置目录\n".as_bytes()));
        assert!(
            snap_child_exit(None, &mut stderr).is_none(),
            "运行中不能阻塞读取输出"
        );
        let result = wait_for_snap_service(
            |_| {},
            || Err("尚未响应".into()),
            |_| panic!("没有启动成功不能连接"),
            || Ok(snap_child_exit(Some(exit_status(2)), &mut stderr)),
        );
        assert_eq!(result.unwrap_err(), "截图服务启动失败：无法访问设置目录");
        assert!(stderr.is_none());
        let mut stderr = Some(std::io::Cursor::new([0xff, 0xff]));
        let result = wait_for_snap_service(
            |_| {},
            || Err("尚未响应".into()),
            |_| panic!("没有启动成功不能连接"),
            || Ok(snap_child_exit(Some(exit_status(2)), &mut stderr)),
        );
        assert!(result.unwrap_err().contains("退出码"));
    }

    #[test]
    fn background_delivery_returns_original_terminal_event_when_window_closes_under_backpressure() {
        thread_local! {
            static FIRST_WAKE: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
        }
        let (channel, receiver) = control::event_channel();
        let mut full = false;
        for index in 0..1024 {
            if channel
                .try_send(Event::Notice(format!("已保存结果 {index}")))
                .is_err()
            {
                full = true;
                break;
            }
        }
        assert!(full, "未读取的窗口事件不能无限堆积");
        let out = EventSender::new(channel);
        let (woke, waiting) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            FIRST_WAKE.with(|slot| *slot.borrow_mut() = Some(woke));
            out.send_with_wake(Event::Error("启动组件失败".into()), || {
                FIRST_WAKE.with(|slot| {
                    if let Some(woke) = slot.borrow_mut().take() {
                        let _ = woke.send(());
                    }
                });
            })
        });
        // 确认发送端已遇到背压，再模拟窗口关闭；不依赖睡眠或线程运行顺序。
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(receiver);
        let error = worker.join().unwrap().unwrap_err();
        assert!(matches!(*error.0, Event::Error(message) if message == "启动组件失败"));
    }

    #[test]
    fn supervisor_reports_lost_host_without_restarting_until_explicit_activation() {
        use mpsc::RecvTimeoutError::{Disconnected, Timeout};
        let mut commands = [
            Ok(SnapCommand::Ensure),
            Err(Timeout),
            Err(Timeout),
            Err(Timeout),
            Ok(SnapCommand::Ensure),
            Err(Disconnected),
        ]
        .into_iter();
        let connections = Cell::new(0);
        let mut outcomes = Vec::new();
        supervise_snap(
            |_| commands.next().expect("通道关闭必须结束循环"),
            |command| {
                run_snap_command(
                    command,
                    || {
                        let prior = connections.get();
                        connections.set(prior + 1);
                        Ok(json!({"ok":true, "connection":prior + 1}))
                    },
                    |request| {
                        assert_eq!(
                            request,
                            &json!({"command":"get-state"})
                        );
                        Err("管道断开".into())
                    },
                    || Ok(()),
                )
            },
            |message| {
                let SnapMessage::Service(result, requested) = message else {
                    panic!("只发布截图后台服务结果")
                };
                outcomes.push((result, requested));
                true
            },
            #[cfg(feature = "perf-tracing")]
            None,
        );
        assert_eq!(
            outcomes,
            [
                (Ok(json!({"ok":true, "connection":1})), SnapRequestKind::Requested),
                (Err("管道断开".into()), SnapRequestKind::Background),
                (Ok(json!({"ok":true, "connection":2})), SnapRequestKind::Requested),
            ]
        );
        assert_eq!(connections.get(), 2);
    }

    #[test]
    fn uncertain_copy_save_only_reads_back_the_committed_settings() {
        use SnapRequestKind::{Background, CopySave};
        let mut commands = [
            Ok(SnapCommand::Request(json!({"command":"save-copy-settings"}))),
            Err(mpsc::RecvTimeoutError::Disconnected),
        ].into_iter();
        let mut requests = Vec::new();
        let mut outcomes = Vec::new();
        supervise_snap(
            |_| commands.next().unwrap(),
            |command| run_snap_command(command, || panic!("不得启动后台"), |request| {
                requests.push(request["command"].as_str().unwrap().to_owned());
                if request["command"] == "get-state" {
                    Ok(json!({"copy_hotkey":"Ctrl+Alt+C"}))
                } else {
                    Err("管道断开".into())
                }
            }, || Ok(())),
            |message| {
                let SnapMessage::Service(result, kind) = message else { panic!("不是后台回执") };
                outcomes.push((kind, result));
                true
            },
            #[cfg(feature = "perf-tracing")]
            None,
        );
        assert_eq!(requests, ["save-copy-settings", "get-state"]);
        assert_eq!(outcomes, [
            (CopySave, Err("管道断开".into())),
            (Background, Ok(json!({"copy_hotkey":"Ctrl+Alt+C"}))),
        ]);
    }

    #[test]
    fn background_supervisor_does_not_retry_after_result_receiver_goes_away() {
        let mut commands = [Ok(SnapCommand::Ensure)].into_iter();
        supervise_snap(
            |_| commands.next().expect("窗口不再收结果后不能重连"),
            |_| (Err("服务启动失败".into()), SnapRequestKind::Requested),
            |message| {
                assert!(
                    matches!(&message, SnapMessage::Service(Err(error), SnapRequestKind::Requested) if error == "服务启动失败")
                );
                false
            },
            #[cfg(feature = "perf-tracing")]
            None,
        );
    }

    #[test]
    fn explicit_normal_background_activation_only_launches_when_both_endpoints_are_absent() {
        let no_probe = || panic!("已有共享控制响应，无需查看旧端点");
        let no_launch = || panic!("未证实后台缺席，不能另启");
        assert!(activate_background_with(|| Ok(Some(String::new())), no_probe, no_launch, no_launch).is_ok());
        assert_eq!(activate_background_with(|| Err("旧后台或连接忙".into()), no_probe, no_launch, no_launch), Err("旧后台或连接忙".into()));
        assert!(activate_background_with(|| Ok(None), || Ok(true), no_launch, no_launch)
            .unwrap_err().contains("现有后台"));
        let probes = Cell::new(0);
        assert!(activate_background_with(
            || {
                let prior = probes.replace(probes.get() + 1);
                Ok((prior == 1).then(String::new))
            },
            || Ok(true), no_launch, no_launch,
        ).is_ok());
        assert_eq!(probes.get(), 2);
        let steps = RefCell::new(Vec::new());
        assert!(activate_background_with(
            || Ok(None), || Ok(false),
            || { steps.borrow_mut().push("启动"); Ok(()) },
            || { steps.borrow_mut().push("激活"); Ok(()) },
        ).is_ok());
        assert_eq!(steps.into_inner(), ["启动", "激活"]);
    }

    #[test]
    fn repeated_foreground_ensure_reconnects_without_starting_a_second_supervisor() {
        let state = Rc::new(RefCell::new(run::initial_state()));
        let commands = RefCell::new(None);
        prepare_snap_receiver(&state, |receiver, _| {
            *commands.borrow_mut() = Some(receiver)
        });
        prepare_snap_receiver(&state, |_, _| panic!("不能为同一窗口创建第二个后台监督"));
        ensure_snap_supervisor(&state);
        ensure_snap_supervisor(&state);
        snap_send_command(&state, SnapCommand::Request(json!({"command":"capture"})));
        let commands = commands.into_inner().unwrap();
        assert!(matches!(commands.try_recv(), Ok(SnapCommand::Ensure)));
        assert!(matches!(commands.try_recv(), Ok(SnapCommand::Ensure)));
        assert!(
            matches!(commands.try_recv(), Ok(SnapCommand::Request(value)) if value["command"] == "capture")
        );
    }

    struct WorkerPid(u32);

    impl SpawnedSnap for WorkerPid {
        fn pid(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn worker_launch_rechecks_shutdown_after_the_capabilities_probe() {
        let gate_open = Cell::new(true);
        let result = launch_snap_worker(
            || {
                if gate_open.get() {
                    Ok(())
                } else {
                    Err("退出已开始".into())
                }
            },
            || Ok("fake-worker.exe".into()),
            |_, _| {
                gate_open.set(false);
                Ok(valid_capabilities())
            },
            || panic!("退出开始后不再定位程序"),
            |_| -> std::io::Result<WorkerPid> { panic!("退出开始后不能启动进程") },
        );
        assert!(matches!(&result, Err(error) if error == "退出已开始"));
    }

    fn valid_capabilities() -> jchtools_file_core::process::CapturedOutput {
        jchtools_file_core::process::CapturedOutput {
            status: exit_status(0),
            stdout: br#"{"shared_xberg_protocol":3,"background_service_protocol":2}"#.to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    #[test]
    fn worker_launch_handles_probe_spawn_and_path_failures_distinctly() {
        let located = || Ok("fake-worker.exe".into());
        let main = || Ok("test dir/JchTools.exe".into());
        let probe = |_: &mut std::process::Command, _: Duration| Ok(valid_capabilities());
        let bad_probe = launch_snap_worker(
            || Ok(()),
            located,
            |_, _| anyhow::bail!("进程超时"),
            main,
            |_| -> std::io::Result<WorkerPid> { panic!("能力未通过不能启动") },
        );
        assert!(matches!(bad_probe, Err(error) if error == "工具箱后台能力检查失败：进程超时"));
        let bad_path = launch_snap_worker(
            || Ok(()),
            located,
            probe,
            || Err(std::io::Error::other("程序路径失效")),
            |_| -> std::io::Result<WorkerPid> { panic!("主程序无法定位") },
        );
        assert!(matches!(bad_path, Err(error) if error == "无法定位主程序：程序路径失效"));
        let bad_spawn = launch_snap_worker(
            || Ok(()),
            located,
            probe,
            main,
            |_| Err::<WorkerPid, _>(std::io::Error::other("系统拒绝")),
        );
        assert!(matches!(bad_spawn, Err(error) if error == "无法启动截图服务：系统拒绝"));
        // 路径含空格时仍传递整个主程序路径；工作进程用它绑定正确安装。
        let started = launch_snap_worker(
            || Ok(()),
            located,
            probe,
            main,
            |cmd| {
                let args = cmd.get_args().collect::<Vec<_>>();
                assert_eq!(
                    args,
                    ["--service", "--main-exe", "test dir/JchTools.exe"].map(std::ffi::OsStr::new)
                );
                Ok(WorkerPid(21))
            },
        );
        assert!(started.is_ok());
    }

    #[test]
    fn forwarded_and_invalid_update_activations_never_start_the_gui() {
        let notification = || {
            ["--update-activation", "通知"]
                .map(std::ffi::OsString::from)
                .into_iter()
        };
        let (_, events) = record_gui_logs(|| {
            launch_gui(
                || None::<()>,
                || Ok(None::<()>),
                notification(),
                |_| panic!("已转发的通知不能在第二个窗口验证"),
                |_, _| panic!("已转发的通知不能打开第二个窗口"),
                #[cfg(feature = "perf-tracing")]
                Instant::now(),
            )
            .unwrap();
            launch_gui(
                || None::<()>,
                || Ok(Some(())),
                notification(),
                |_| false,
                |_, _| panic!("失效通知不能弹出窗口"),
                #[cfg(feature = "perf-tracing")]
                Instant::now(),
            )
            .unwrap();
        });
        assert!(
            events
                .iter()
                .all(|event| !event.fields.contains_key("event")),
            "没有启动窗口不能产生启动完成诊断"
        );

        let diagnostic_available = Cell::new(false);
        let log_handle = RefCell::new(None);
        let (result, events) = record_gui_logs(|| {
            launch_gui(
                || {
                    diagnostic_available.set(true);
                    Some(())
                },
                || {
                    assert!(
                        diagnostic_available.get(),
                        "抢占实例失败也应已有诊断记录能力"
                    );
                    Ok(Some(()))
                },
                notification(),
                |mut args| args.next().as_deref() == Some(std::ffi::OsStr::new("通知")),
                |(), resources| {
                    let diagnostic = resources.diagnostic.expect("早期窗口故障前应保留诊断");
                    assert!(diagnostic.upgrade().is_some());
                    *log_handle.borrow_mut() = Some(diagnostic);
                    anyhow::bail!("创建主窗口失败")
                },
                #[cfg(feature = "perf-tracing")]
                Instant::now(),
            )
        });
        assert_eq!(result.unwrap_err().to_string(), "创建主窗口失败");
        assert!(events.iter().any(|event| event
            .fields
            .get("event")
            .is_some_and(|event| event == "gui_failed")));
        assert!(
            log_handle.into_inner().unwrap().upgrade().is_none(),
            "启动失败后不能保留日志资源"
        );
    }

    #[test]
    fn direct_launch_does_not_depend_on_update_verification() {
        let arguments = |first: &str| [std::ffi::OsString::from(first), "通知".into()].into_iter();
        assert!(startup_activation_allowed(
            arguments("--settings"),
            |_| panic!("设置页不应验证更新")
        ));
        assert!(startup_activation_allowed(
            arguments("--update-activation"),
            |mut args| args.next().as_deref() == Some(std::ffi::OsStr::new("通知"))
        ));
        assert!(!startup_activation_allowed(
            arguments("--update-activation"),
            |_| false
        ));
    }

    #[cfg(windows)]
    #[test]
    fn existing_instance_or_shutdown_prevents_opening_a_second_window() {
        let result = claim_or_forward(
            || Ok(false),
            || Ok(None::<()>),
            || Some("settings".into()),
            |message| {
                if message == "settings" {
                    Err("原窗口无法显示".into())
                } else {
                    Ok(true)
                }
            },
        );
        assert_eq!(result, Err("原窗口无法显示".into()));
        let first = Cell::new(true);
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(if first.replace(false) { None } else { Some(()) }),
                || Some("open".into()),
                |_| Ok(false),
            ),
            Ok(Some(())),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(None::<()>),
                || Some("update:notice".into()),
                |_| Err("更新通知已失效".into()),
            ),
            Ok(None),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(None::<()>),
                || None,
                |_| panic!("不转发残缺通知"),
            ),
            Ok(None)
        );
        assert_eq!(
            claim_or_forward(
                || Ok(true),
                || -> Result<Option<()>, String> { panic!("退出中不能重新声明") },
                || panic!("退出中不解析唤起"),
                |_| panic!("退出中不转发"),
            ),
            Ok(None)
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(Some(())),
                || panic!("首次启动不需要转发"),
                |_| panic!("首次启动不需要转发"),
            ),
            Ok(Some(()))
        );
    }

    #[test]
    fn cancellation_stops_all_overlapping_initializations_and_the_active_task() {
        let mut state = run::initial_state();
        let engine = Arc::new(Control::default());
        let convert = Arc::new(AtomicBool::new(false));
        let prepare = Arc::new(AtomicBool::new(false));
        let snap = Arc::new(AtomicBool::new(false));
        state.control = Some(engine.clone());
        state.convert_cancel = Some(convert.clone());
        state.convert_init_cancel = Some(prepare.clone());
        state.snap_init_cancel = Some(snap.clone());
        state.cancel_all_running();
        assert!(
            engine.is_cancelled()
                && [convert, prepare, snap]
                    .iter()
                    .all(|flag| flag.load(Ordering::Acquire))
        );
    }

    #[test]
    fn wake_coalesces_until_drain_and_allows_retry_after_scheduler_failure() {
        static QUEUED: AtomicBool = AtomicBool::new(false);
        let calls = Rc::new(Cell::new(0));
        EVENT_LOOP_DRAIN.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new({
                let calls = calls.clone();
                move || {
                    calls.set(calls.get() + 1);
                    request_wake(&QUEUED, || true);
                }
            }))
        });
        request_wake(&QUEUED, || false);
        let submitted = Cell::new(false);
        request_wake(&QUEUED, || {
            submitted.set(true);
            true
        });
        request_wake(&QUEUED, || panic!("合并重复通知"));
        assert!(submitted.get());
        drain_events(&QUEUED);
        request_wake(&QUEUED, || panic!("排空期间的新事件已登记下一轮唤醒"));
        EVENT_LOOP_DRAIN.with(|slot| *slot.borrow_mut() = None);
        drain_events(&QUEUED);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn ui_event_sender_preserves_a_terminal_event_and_reports_disconnection() {
        let (channel, receiver) = control::event_channel();
        let out = EventSender::new(channel);
        out.send_with_wake(Event::Failed("任务未完成".into()), || {})
            .unwrap();
        assert!(
            matches!(receiver.try_recv(), Ok(Event::Failed(message)) if message == "任务未完成")
        );
        drop(receiver);
        let failure = out
            .send_with_wake(Event::Error("已关闭".into()), || {
                panic!("收端关闭时无须唤醒")
            })
            .unwrap_err();
        assert!(matches!(*failure.0, Event::Error(message) if message == "已关闭"));
    }

    #[test]
    fn saturated_queue_does_not_block_the_ui_or_lose_a_terminal_result() {
        let (channel, receiver) = control::event_channel();
        let mut queued = 0;
        while channel
            .try_send(Event::Notice(format!("通知 {queued}")))
            .is_ok()
        {
            queued += 1;
            assert!(queued <= 1024, "可靠事件队列应有界");
        }
        let (done, returned) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let out = EventSender::new(channel);
            done.send(out.send_with_wake(Event::Error("转换失败".into()), || {}))
                .unwrap();
        });
        // 还未消费队列时，界面调用就必须返回。
        returned
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        for index in 0..queued {
            assert!(
                matches!(receiver.try_recv(), Ok(Event::Notice(text)) if text == format!("通知 {index}"))
            );
        }
        assert!(
            matches!(receiver.recv_timeout(Duration::from_secs(3)), Ok(Event::Error(text)) if text == "转换失败")
        );
        thread.join().unwrap();
    }

    #[test]
    fn a_responding_snap_worker_is_not_replaced_after_failed_attachment() {
        let result = ensure_snap_connection(
            |request| {
                // 旧服务即使支持共享 Xberg，也不满足新宿主控制协议。
                match request["command"].as_str() {
                    Some("ping") => Ok(Some(
                        json!({"ok":true,"shared_xberg_protocol":3,"background_service_protocol":1}),
                    )),
                    _ => Err("老版本未识别该命令".into()),
                }
            },
            |ping| {
                attach_main_exe(
                    ping,
                    || panic!("协议不兼容时不查询路径"),
                    |_| panic!("协议不兼容时不请求"),
                )
            },
            |_| panic!("不能另起独占进程"),
        );
        assert!(result.unwrap_err().contains("未启动第二个引擎"));

        let result = ensure_snap_connection(
            |_| Err("无法确认管道对端归属".into()),
            |_| panic!("禁止向不明宿主发命令"),
            |_| panic!("无法确认时不能另起后台"),
        );
        assert_eq!(result.unwrap_err(), "无法确认管道对端归属");

        let result = ensure_snap_connection(
            |_| Ok(None),
            |_| panic!("尚无可连接的工作进程"),
            |_| Err("退出中".into()),
        );
        assert_eq!(result.unwrap_err(), "退出中");
    }

    #[test]
    fn snap_attachment_only_succeeds_after_worker_accepts_the_main_executable() {
        let ping = json!({"ok":true,"shared_xberg_protocol":3,"background_service_protocol":2,"ready":false});
        let main_path = PathBuf::from("test dir").join("JchTools.exe");
        let attached = attach_main_exe(
            ping.clone(),
            || Ok(main_path.clone()),
            |request| {
                assert_eq!(
                    request,
                    &json!({"command":"attach-main-exe","path":main_path})
                );
                Ok(json!({"ok":true}))
            },
        )
        .unwrap();
        assert_eq!(attached, ping);
        assert!(attach_main_exe(
            ping.clone(),
            || Err(std::io::Error::other("路径不可读")),
            |_| panic!("没有路径时不能请求")
        )
        .unwrap_err()
        .contains("无法定位主程序"));
        assert_eq!(
            attach_main_exe(
                ping.clone(),
                || Ok(main_path.clone()),
                |_| Ok(json!({"ok":false,"error":"版本路径已注销"}))
            )
            .unwrap_err(),
            "版本路径已注销"
        );
        assert!(attach_main_exe(ping, || Ok(main_path), |_| Ok(json!({})))
            .unwrap_err()
            .contains("截图服务更新主程序路径失败"));
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn refuses_invalid_truncated_or_failed_worker_capability_probes() {
        use jchtools_file_core::process::CapturedOutput;
        let valid = r#"{"shared_xberg_protocol":3,"background_service_protocol":2}"#;
        for (code, truncated, stdout, compatible) in [
            (0, false, valid, true),
            (1, false, valid, false),
            (0, true, valid, false),
            (0, false, "{", false),
            (0, false, r#"{"shared_xberg_protocol":3}"#, false),
            (
                0,
                false,
                r#"{"shared_xberg_protocol":2,"background_service_protocol":2}"#,
                false,
            ),
            (
                0,
                false,
                r#"{"shared_xberg_protocol":3,"background_service_protocol":1}"#,
                false,
            ),
        ] {
            let output = CapturedOutput {
                status: exit_status(code),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
                stdout_truncated: truncated,
                stderr_truncated: false,
            };
            match validate_snap_capabilities(&output, "test") {
                Ok(()) => assert!(compatible),
                Err(error) => assert!(!compatible && error.contains("不会启动旧版独占引擎")),
            }
        }
    }

    #[test]
    fn startup_wait_reports_early_exit_or_no_response_instead_of_claiming_ready() {
        let lost_pipe = || Err("尚未响应".into());
        for (stderr, expected) in [
            ("  缺少运行组件\n", "截图服务启动失败：缺少运行组件"),
            ("", "退出码"),
        ] {
            let error = wait_for_snap_service(
                |_| {},
                lost_pipe,
                |_| panic!("未连接不能交接"),
                || Ok(Some((exit_status(27), stderr.into()))),
            )
            .unwrap_err();
            assert!(error.contains(expected));
        }

        let attempts = Cell::new(0);
        let error = wait_for_snap_service(
            |interval| {
                assert_eq!(interval, Duration::from_millis(150));
                attempts.set(attempts.get() + 1);
            },
            lost_pipe,
            |_| panic!("未连接不能交接"),
            || Ok(None),
        )
        .unwrap_err();
        assert_eq!(attempts.get(), 30);
        assert!(error.contains("未响应") && error.contains("点击重连"));

        let error = wait_for_snap_service(
            |_| {},
            lost_pipe,
            |_| panic!("未连接不能交接"),
            || Err(std::io::Error::other("不可读")),
        )
        .unwrap_err();
        assert!(error.contains("服务状态不可读"));

        let ping = json!({"ok":true});
        assert_eq!(
            wait_for_snap_service(
                |_| {},
                || Ok(ping.clone()),
                |_| Err("交接失败".into()),
                || panic!("已响应，无需读退出状态"),
            )
            .unwrap_err(),
            "交接失败"
        );
    }

    #[test]
    fn supervisor_heartbeat_is_read_only_and_preserves_exit_gate_on_failed_requests() {
        let command = snap_idle_command(true).unwrap();
        let (response, requested) = run_snap_command(
            command,
            || panic!("不能为心跳拉起新进程"),
            |request| {
                assert_eq!(
                    request,
                    &json!({"command":"get-state"})
                );
                Err("连接断开".into())
            },
            || Err("托盘请求退出".into()),
        );
        assert_eq!(requested, SnapRequestKind::Background);
        assert_eq!(response.unwrap_err(), "托盘请求退出");
        assert!(snap_idle_command(false).is_none());

        let command = SnapCommand::Ensure;
        let (response, requested) = run_snap_command(
            command,
            || Ok(json!({"ok":true})),
            |_| panic!("必须先恢复连接"),
            || panic!("连接成功时无需再次检查"),
        );
        assert_eq!(requested, SnapRequestKind::Requested);
        assert_eq!(response.unwrap(), json!({"ok":true}));
    }
}
