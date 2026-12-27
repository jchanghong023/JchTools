//! GUI 运行入口的装配主体：initial_state 与 run_gui（自 gui.rs 拆分）。
use jchtools_foundation::tool_catalog::tools;
use super::{
    center_window, control, mpsc, reset_tool_list,
    settings, sync_ready_after_directory, system_dark, wire_codeagent, wire_markdown_converter,
    wire_md_git, wire_scheduled_tasks, wire_settings, wire_snap_ocr, wire_sync,
    wire_system_pressure, wire_task_lifecycle, AppWindow, Arc, Cell, ComponentHandle, Config,
    ConvertCounts, Duration, Event, EventSender, HashMap, IdleDirectoryQueue, Instant, PageKey, PathBuf,
    PlanLoadSync, Rc, RefCell, Result, RuntimeMode, State, Tool, UiPump, VecDeque,
    EVENT_LOOP_DRAIN,
};

/// 启动总耗时只收尾一次；渲染结束指场景绘制完成，尚不代表系统已呈现。
#[cfg(feature = "perf-tracing")]
pub(super) struct StartupPerf {
    started: Instant,
    finished: Cell<bool>,
    pub(super) stage: Cell<&'static str>,
    parent: tracing::Span,
}

#[cfg(feature = "perf-tracing")]
impl StartupPerf {
    pub(super) fn new(started: Instant, parent: tracing::Span) -> Self {
        Self {
            started,
            finished: Cell::new(false),
            stage: Cell::new("gui_window_create"),
            parent,
        }
    }

    pub(super) fn finish(&self, outcome: &'static str, endpoint: &'static str) {
        if self.finished.replace(true) {
            return;
        }
        let _parent = self.parent.enter();
        tracing::info!(
            target: "perf",
            event = "gui_startup_finished",
            outcome,
            endpoint,
            elapsed_ms = self.started.elapsed().as_secs_f64() * 1000.0,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Extract,
    Snap,
    Settings,
    About,
}

#[cfg(windows)]
pub(super) fn activation_message(args: impl Iterator<Item = std::ffi::OsString>) -> Option<String> {
    let mut args = args.peekable();
    if args
        .peek()
        .is_some_and(|argument| argument == "--update-activation")
    {
        args.next();
        let uri = args.next()?.into_string().ok()?;
        return args.next().is_none().then(|| format!("update:{uri}"));
    }
    Some(
        match Entry::from_args(args) {
            Entry::Extract => "open",
            Entry::Snap => "snap",
            Entry::Settings => "settings",
            Entry::About => "about",
        }
        .into(),
    )
}

#[cfg(windows)]
struct Activation {
    entry: Entry,
    update: Option<String>,
}

#[cfg(windows)]
fn parse_activation(
    message: &str,
    exiting: impl FnOnce() -> Result<bool, String>,
    verify_update: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<Activation, String> {
    if exiting()? {
        return Err("秒启工具箱正在退出".into());
    }
    let (entry, update) = match message {
        "open" => (Entry::Extract, None),
        "about" => (Entry::About, None),
        "settings" => (Entry::Settings, None),
        "snap" => (Entry::Snap, None),
        _ => {
            let uri = message
                .strip_prefix("update:")
                .ok_or("无法识别要打开的工具箱页面")?;
            (
                Entry::About,
                Some(verify_update(uri)?.ok_or("更新通知已失效")?),
            )
        }
    };
    Ok(Activation { entry, update })
}

#[cfg(windows)]
fn wire_activation(
    ui: &AppWindow,
    listener: jchtools_foundation::app_exit::ControlListener,
    background: &ForegroundBackground,
    closed: Arc<std::sync::atomic::AtomicBool>,
) -> Result<jchtools_foundation::app_exit::ScopedControlListener, String> {
    use slint::winit_030::WinitWindowAccessor;
    let weak = ui.as_weak();
    let background = background.clone();
    listener.start_scoped(move |message| {
        use jchtools_foundation::background_runtime::{FOREGROUND_CLOSED, FOREGROUND_STATUS_REQUEST};
        use std::sync::atomic::Ordering;
        if message == FOREGROUND_STATUS_REQUEST {
            return Ok(if closed.load(Ordering::Acquire) { FOREGROUND_CLOSED } else { "" }.into());
        }
        if closed.load(Ordering::Acquire) && !message.starts_with("update:")
            && !super::exit_paused() && !jchtools_foundation::app_exit::exiting()?
        {
            return Ok(FOREGROUND_CLOSED.into());
        }
        receive_activation(
            &message,
            super::exit_paused,
            jchtools_foundation::app_exit::exiting,
            jchtools_assets::app_update::verify_activation,
            |activation| {
                let background = background.clone();
                let (reply, response) = mpsc::sync_channel(1);
                if weak.upgrade_in_event_loop(move |ui| {
                    let destination_activates_background = activation.entry != Entry::About;
                    let applied = apply_activation(
                        activation,
                        super::exit_stopping(),
                        |page| ui.invoke_navigation(page),
                        || ui.window().is_visible(),
                        || ui.show(),
                        || {
                            super::cross_clipboard::restore_hidden_window(&ui);
                            ui.window().set_minimized(false);
                            let _ = ui
                                .window()
                                .with_winit_window(|window| window.focus_window());
                        },
                        |version| super::update::install_notification(&ui, &version),
                    );
                    if destination_activates_background && applied.is_ok() {
                        background.normal_open();
                    }
                    let _ = reply.send(applied);
                }).is_err() {
                    return Err("工具箱主窗口已经关闭".into());
                }
                response.recv_timeout(Duration::from_millis(750))
                    .map_err(|_| "主窗口暂时没有响应".to_owned())?
            },
        )
    })
}

#[cfg(windows)]
fn receive_activation(
    message: &str,
    paused: impl FnOnce() -> bool,
    exiting: impl FnOnce() -> Result<bool, String>,
    verify_update: impl FnOnce(&str) -> Result<Option<String>, String>,
    dispatch: impl FnOnce(Activation) -> Result<(), String>,
) -> Result<String, String> {
    let activation = parse_activation(
        message,
        || if paused() { Ok(true) } else { exiting() },
        verify_update,
    )?;
    dispatch(activation).map(|()| String::new())
}

#[cfg(windows)]
fn apply_activation<E: std::fmt::Display>(
    activation: Activation,
    stopping: bool,
    navigate: impl FnOnce(PageKey),
    visible: impl FnOnce() -> bool,
    show: impl FnOnce() -> Result<(), E>,
    focus: impl FnOnce(),
    install: impl FnOnce(String),
) -> Result<(), String> {
    if stopping {
        return Err("秒启工具箱正在退出".into());
    }
    if let Some(version) = activation.update.filter(|version| !version.is_empty()) {
        // 通知明确授权的是打开安装向导，不切换主窗口页面，也不要求主窗口可见。
        install(version);
        return Ok(());
    }
    if activation.entry != Entry::Extract {
        navigate(activation.entry.page());
    }
    if !visible() {
        if let Err(error) = show() {
            tracing::warn!(reason = %jchtools_foundation::logging::safe_error(&error.to_string()), "无法显示已运行的主窗口");
            return Err(error.to_string());
        }
    }
    focus();
    tracing::info!(event = "gui_activation_applied", "已在界面线程处理窗口显示与聚焦请求");
    Ok(())
}

fn startup_entry(
    update_activation: Option<&str>,
    args: impl Iterator<Item = std::ffi::OsString>,
) -> Entry {
    if update_activation.is_some() {
        Entry::About
    } else {
        Entry::from_args(args)
    }
}

impl Entry {
    pub(super) fn from_args(mut args: impl Iterator<Item = std::ffi::OsString>) -> Self {
        let mut entry = Self::Extract;
        let Some(first) = args.next() else {
            return entry;
        };
        let mut rest = args.peekable();
        if first == "--update-about" && rest.peek().is_none() {
            return Self::About;
        }
        for arg in std::iter::once(first).chain(rest) {
            if arg == "--settings" {
                return Self::Settings;
            }
            if arg == "--snap-ocr-settings" {
                entry = Self::Snap;
            }
        }
        entry
    }

    fn page(self) -> PageKey {
        match self {
            Self::Settings => PageKey::Settings,
            Self::About => PageKey::About,
            Self::Extract => PageKey::Extract,
            Self::Snap => PageKey::SnapOcr,
        }
    }

    fn open(self, ui: &AppWindow) {
        let page = self.page();
        if matches!(page, PageKey::Settings | PageKey::About) {
            reset_tool_list(ui);
        }
        ui.invoke_navigation(page);
    }
}

fn show_startup_page(
    ui: &AppWindow,
    update_activation: Option<&str>,
    args: impl Iterator<Item = std::ffi::OsString>,
) -> Entry {
    ui.set_tool_count(i32::try_from(tools().len()).unwrap_or(i32::MAX));
    let entry = startup_entry(update_activation, args);
    entry.open(ui);
    entry
}

/// 只接受首个可用信号，后续重绘和最小化不重复发起服务。
fn once_after_frame<F: FnOnce(&'static str)>(
    start: F,
    schedule: impl Fn(F, &'static str),
) -> impl Fn(&'static str) {
    let pending = Cell::new(Some(start));
    move |endpoint| {
        if let Some(start) = pending.take() {
            schedule(start, endpoint);
        }
    }
}

fn first_frame_fallback(
    event: &slint::winit_030::winit::event::WindowEvent,
    redraw: &mut bool,
) -> Option<&'static str> {
    use slint::winit_030::winit::event::WindowEvent;
    match event {
        // Winit 的事件过滤器先于同步 draw 调用；等本次事件处理完成再交接。
        WindowEvent::RedrawRequested if *redraw => {
            *redraw = false;
            Some("first_redraw_returned")
        }
        WindowEvent::Occluded(true) => Some("window_occluded"),
        WindowEvent::Resized(size) if size.width == 0 || size.height == 0 => {
            Some("window_minimized")
        }
        _ => None,
    }
}

fn blocks_input_during_exit(event: &slint::winit_030::winit::event::WindowEvent) -> bool {
    use slint::winit_030::winit::event::WindowEvent;
    matches!(
        event,
        WindowEvent::KeyboardInput { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::Ime(_)
            | WindowEvent::DroppedFile(_)
    )
}

fn frame_window_event(
    event: &slint::winit_030::winit::event::WindowEvent,
    paused: bool,
    redraw: &mut bool,
    dispatch: impl FnOnce(&'static str),
    drop_file: impl FnOnce(&std::path::Path),
    refresh_theme: impl FnOnce(),
) -> slint::winit_030::EventResult {
    use slint::winit_030::{winit::event::WindowEvent, EventResult};
    if paused && blocks_input_during_exit(event) {
        return EventResult::PreventDefault;
    }
    if let Some(endpoint) = first_frame_fallback(event, redraw) {
        dispatch(endpoint);
    }
    match event {
        WindowEvent::DroppedFile(path) => drop_file(path),
        WindowEvent::ThemeChanged(_) => refresh_theme(),
        _ => {}
    }
    EventResult::Propagate
}

fn refresh_followed_theme(theme: i32, read: impl FnOnce() -> bool, apply: impl FnOnce(bool)) {
    if theme == 0 {
        apply(read());
    }
}

fn rendered_frame(
    state: slint::RenderingState,
    #[cfg(feature = "perf-tracing")] startup: &StartupPerf,
    dispatch: impl FnOnce(&'static str),
) {
    if matches!(state, slint::RenderingState::AfterRendering) {
        #[cfg(feature = "perf-tracing")]
        startup.finish("ok", "first_after_rendering");
        dispatch("first_after_rendering");
    }
}

fn start_deferred_services(
    endpoint: &'static str,
    #[cfg(feature = "perf-tracing")] startup: &StartupPerf,
    start: impl FnOnce(),
) {
    #[cfg(feature = "perf-tracing")]
    if endpoint != "first_after_rendering" {
        startup.finish("ok", endpoint);
    }
    #[cfg(not(feature = "perf-tracing"))]
    let _ = endpoint;
    start();
}

fn when_clipboard_ready<T>(slot: &std::rc::Weak<std::cell::OnceCell<T>>, handle: impl FnOnce(&T)) {
    if let Some(slot) = slot.upgrade() {
        if let Some(controller) = slot.get() {
            handle(controller);
        }
    }
}

/// H-09：绘制通知与软件重绘共用一次性交接。绘制栈内不启动线程或执行 I/O。
fn observe_first_frame(
    ui: &AppWindow,
    clipboard: std::rc::Weak<std::cell::OnceCell<Rc<super::cross_clipboard::Controller>>>,
    #[cfg(feature = "perf-tracing")] startup: &Rc<StartupPerf>,
    start: impl FnOnce() + 'static,
) {
    use slint::winit_030::WinitWindowAccessor;

    let dispatch = Rc::new(once_after_frame(
        {
            #[cfg(feature = "perf-tracing")]
            let perf = startup.clone();
            move |endpoint| {
                start_deferred_services(
                    endpoint,
                    #[cfg(feature = "perf-tracing")]
                    &perf,
                    start,
                )
            }
        },
        |start, endpoint| slint::Timer::single_shot(Duration::ZERO, move || start(endpoint)),
    ));
    #[cfg(feature = "perf-tracing")]
    let perf = startup.clone();
    let rendered = dispatch.clone();
    let supported = ui
        .window()
        .set_rendering_notifier(move |state, _| {
            rendered_frame(
                state,
                #[cfg(feature = "perf-tracing")]
                &perf,
                |endpoint| rendered(endpoint),
            );
        })
        .is_ok();
    #[cfg(feature = "perf-tracing")]
    tracing::info!(target: "perf", event = "gui_startup_render_observer", supported);

    let weak = ui.as_weak();
    let mut redraw = !supported;
    ui.window().on_winit_window_event(move |_, event| {
        use slint::winit_030::winit::event::WindowEvent;
        if matches!(event, WindowEvent::Occluded(_) | WindowEvent::Resized(_)
            | WindowEvent::Focused(_) | WindowEvent::RedrawRequested)
        {
            when_clipboard_ready(&clipboard, |controller| controller.observation_changed());
        }
        if let WindowEvent::Focused(active) = event {
            if let Some(ui) = weak.upgrade() {
                ui.set_window_active(*active);
            }
        }
        frame_window_event(
            event,
            super::exit_paused(),
            &mut redraw,
            |endpoint| dispatch(endpoint),
            |path| when_clipboard_ready(&clipboard, |controller| controller.drop_file(path)),
            || {
                if let Some(ui) = weak.upgrade() {
                    refresh_followed_theme(ui.get_theme(), system_dark, |dark| {
                        ui.set_system_dark(dark)
                    });
                }
            },
        )
    });
}

/// 仅构造会话状态。内置规则在打开可编辑分区时按需读取。
pub(super) fn initial_state() -> State {
    jchtools_foundation::perf_span!("gui_initial_state");
    let (fail_sender, fail_receiver) = mpsc::channel();
    let (snap_sender, snap_receiver) = mpsc::channel();
    let (idle_directory_sender, idle_directory_receiver) = mpsc::channel();
    State {
        config: Config::default(),
        asset_checks: settings::AssetChecks::default(),
        invalid_rule_inputs: HashMap::new(),
        section: "去重".into(),
        task: None,
        control: None,
        logs: VecDeque::new(),
        convert_logs: VecDeque::new(),
        page: 0,
        page_starts: vec![0],
        started: Instant::now(),
        close_after: false,
        pending_selection: 0,
        plan_recompute_inflight: 0,
        plan_recompute_failed: false,
        plan_page_pending: false,
        applying: false,
        extracting: false,
        planned: 0,
        plan_filter: None,
        show_advanced: false,
        tool: Tool::Organizer,
        tool_history: HashMap::new(),
        file_tool_drafts: [None, None],
        organizer_draft_revision: 0,
        organizer_analysis_revision: 0,
        organizer_task_revision: 0,
        runtime: RuntimeMode::Organizer,
        md_pending: None,
        git_shared: None,
        convert_cancel: None,
        convert_current: String::new(),
        convert_init_cancel: None,
        convert_preparing: false,
        convert_pending_options: None,
        convert_counts: ConvertCounts::default(),
        convert_readiness_generation: 0,
        convert_readiness_missed: false,
        convert_preflight_generation: 0,
        settings_generation: 0,
        plan_load: Arc::new(PlanLoadSync::default()),
        readiness_status_pending: Cell::new(false),
        idle_directory_generation: Cell::new(0),
        idle_directory_queue: Arc::new(std::sync::Mutex::new(IdleDirectoryQueue::default())),
        idle_directory_sender,
        idle_directory_receiver: RefCell::new(idle_directory_receiver),
        extract_task: None,
        fail_page: 0,
        fail_requested_page: 0,
        fail_page_starts: vec![0],
        fail_gen: 0,
        fail_sender,
        fail_receiver: RefCell::new(fail_receiver),
        extract_generation: 0,
        extract_count_cancel: None,
        snap_init_cancel: None,
        snap_generation: 0,
        snap_commands: None,
        snap_sender,
        snap_receiver: RefCell::new(snap_receiver),
        codeagent_observer: None,
        codeagent_sharing: super::codeagent_sharing::SharingUi::default(),
    }
}

/// 首屏交接后恢复后台并迁移目录，再允许截图服务启动和自动预热。
fn spawn_startup_settings_load(
    request: StartupRestore,
    #[cfg(windows)] exit: (
        impl FnOnce() -> Result<bool, String> + Send + 'static,
        impl FnOnce() + Send + 'static,
    ),
    resume_background: impl FnOnce() -> Result<(), String> + Send + 'static,
    migrate: impl FnOnce(&std::sync::atomic::AtomicBool, &mut dyn FnMut(String)) -> Result<(), String>
        + Send
        + 'static,
    snapshot: impl FnOnce() -> Result<String, String> + Send + 'static,
    publish: impl FnMut(Event) -> bool + Send + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_startup_load(
        request.generation,
        move |progress| {
            restore_startup_runtime(
                request.resume,
                #[cfg(windows)]
                exit.0,
                #[cfg(windows)]
                exit.1,
                resume_background,
                || migrate(&request.cancel, progress),
            )
        },
        snapshot,
        publish,
    )
}

fn spawn_startup_load(
    settings_generation: u64,
    restore_runtime: impl FnOnce(&mut dyn FnMut(String)) -> Result<(), String> + Send + 'static,
    snapshot: impl FnOnce() -> Result<String, String> + Send + 'static,
    publish: impl FnMut(Event) -> bool + Send + 'static,
) -> std::thread::JoinHandle<()> {
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    jchtools_foundation::perf_span!("gui_startup_settings_dispatch");
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        jchtools_foundation::perf_span!("gui_startup_settings_load");
        load_startup_settings(settings_generation, restore_runtime, snapshot, publish);
    })
}

fn load_startup_settings(
    settings_generation: u64,
    restore_runtime: impl FnOnce(&mut dyn FnMut(String)) -> Result<(), String>,
    snapshot: impl FnOnce() -> Result<String, String>,
    mut publish: impl FnMut(Event) -> bool,
) {
    // S1-01：启动快照用独立前缀，界面侧不把它当设置操作终态（不清标志、
    // 不消费 close_after），避免迟到快照在任务运行中提前退出或抹掉初始化状态。
    let mut migration_status = None;
    let migration = {
        jchtools_foundation::perf_span!("gui_startup_runtime_migration");
        restore_runtime(&mut |message| {
            publish(Event::Status(format!(
                "SETTINGS_PROGRESS|{settings_generation}|{message}"
            )));
            migration_status = Some(message);
        })
    };
    // 只等迁移结束，不要求迁移或快照读取成功：托盘及截图复制不依赖 OCR。
    publish(Event::Notice("SETTINGS_MIGRATION_FINISHED".into()));
    #[cfg(feature = "perf-tracing")]
    let migration_ok = migration.is_ok();
    let result = {
        jchtools_foundation::perf_span!("gui_startup_settings_snapshot");
        snapshot()
    }
    .and_then(|payload| {
        let status = migration.err().or(migration_status);
        if let Some(error) = status {
            let mut value: serde_json::Value = serde_json::from_str(&payload)
                .map_err(|error| format!("无法读取设置状态：{error}"))?;
            value["status"] = serde_json::Value::String(error);
            return Ok(value.to_string());
        }
        Ok(payload)
    });
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "gui_startup_settings_checked",
        generation = settings_generation,
        migration_ok,
        snapshot_ok = result.is_ok(),
    );
    let event = match result {
        Ok(payload) => Event::Notice(format!("SETTINGS_LOADED|{settings_generation}|{payload}")),
        Err(error) => Event::Error(format!("SETTINGS_LOAD_ERR|{settings_generation}|{error}")),
    };
    let delivered = publish(event);
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "gui_startup_settings_delivered",
        generation = settings_generation,
        delivered,
    );
    let _ = delivered;
}

fn restore_startup_runtime(
    resume: bool,
    #[cfg(windows)] register_exit: impl FnOnce() -> Result<bool, String>,
    #[cfg(windows)] quit: impl FnOnce(),
    resume_background: impl FnOnce() -> Result<(), String>,
    migrate: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    #[cfg(windows)]
    match register_exit() {
        Ok(true) => (),
        Ok(false) => {
            quit();
            return Err("工具箱正在退出".into());
        }
        Err(error) => tracing::warn!(%error, "托盘退出通道不可用，主界面仍可独立使用"),
    }
    if resume {
        resume_background()?;
    }
    migrate()
}

fn prepare_first_frame<T>(
    window: &slint::Weak<AppWindow>,
    session: &std::rc::Weak<T>,
    stopping: impl FnOnce() -> bool,
    entry: Entry,
    start_diagnostics: impl FnOnce(),
    normal_window: impl FnOnce(&AppWindow) -> bool,
    center: impl FnOnce(&AppWindow),
) -> Option<(AppWindow, Rc<T>, bool)> {
    let ui = window.upgrade()?;
    let session = session.upgrade()?;
    if stopping() {
        return None;
    }
    start_diagnostics();
    // 初次映射后 Windows 可能重置窗口位置；最小化和最大化时不应重定位。
    if normal_window(&ui) {
        center(&ui);
    }
    // 关于页必须可独立打开，不为检查或安装更新拉起常驻 OCR。
    Some((ui, session, entry != Entry::About))
}

type StartupWorker = RefCell<Option<std::thread::JoinHandle<()>>>;

struct FirstFrameServices<C, O> {
    // 窗口与观察者均持有剪贴板槽；窗口关闭时统一释放。
    clipboard: Rc<std::cell::OnceCell<C>>,
    observers: std::cell::OnceCell<O>,
    startup_worker: Rc<StartupWorker>,
    migration_cancel: Arc<std::sync::atomic::AtomicBool>,
}

struct FirstFrameContext<'a> {
    ui: &'a AppWindow,
    state: &'a Rc<RefCell<State>>,
    out: &'a EventSender,
    resume: bool,
}

struct StartupRestore {
    generation: u64,
    resume: bool,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl<C, O> FirstFrameServices<C, O> {
    fn new() -> Self {
        Self {
            clipboard: Rc::new(std::cell::OnceCell::new()),
            observers: std::cell::OnceCell::new(),
            startup_worker: Rc::new(RefCell::new(None)),
            migration_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn start(
        &self,
        frame: FirstFrameContext<'_>,
        connect_clipboard: impl FnOnce() -> C,
        resume_snap: impl FnOnce(),
        open_observers: impl FnOnce(&Self) -> O,
        enable_update: impl FnOnce(),
        restore: impl FnOnce(StartupRestore) -> std::thread::JoinHandle<()>,
    ) {
        self.clipboard.get_or_init(connect_clipboard);
        if frame.resume {
            resume_snap();
        }
        self.observers.get_or_init(|| open_observers(self));
        enable_update();
        let generation = frame.state.borrow().settings_generation;
        *self.startup_worker.borrow_mut() = Some(restore(StartupRestore {
            generation,
            resume: frame.resume,
            cancel: Arc::clone(&self.migration_cancel),
        }));
        settings::page_changed(frame.ui, frame.state, frame.out);
    }
}

fn choose_tool_directory(
    tool: Tool,
    entered: &std::path::Path,
    exists: impl FnOnce(&std::path::Path) -> bool,
    select: impl FnOnce(&str, Option<&std::path::Path>) -> Option<PathBuf>,
) -> Option<PathBuf> {
    // 两个工具页共用此回调：标题不得把「整理」文案带到解压页。
    let title = if tool == Tool::Extract {
        "选择需要解压的目录"
    } else {
        "选择需要整理的目录"
    };
    // 已经输入过目录时从这里开始，省掉用户重新导航一遍。
    let start = exists(entered).then_some(entered);
    super::logged_file_dialog("选择工具目录", start, || select(title, start))
}

fn initialize_session<W>(
    create_window: impl FnOnce() -> Result<W>,
    state_root: impl FnOnce() -> Result<PathBuf, String>,
    #[cfg(feature = "perf-tracing")] startup: &StartupPerf,
) -> Result<(W, Result<PathBuf, String>, Rc<RefCell<State>>)> {
    let ui = {
        jchtools_foundation::perf_span!("gui_window_create");
        create_window()?
    };
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_initial_state");
    let theme_root = state_root();
    let state = Rc::new(RefCell::new(State {
        asset_checks: settings::AssetChecks::startup_pending(),
        ..initial_state()
    }));
    Ok((ui, theme_root, state))
}

fn pick_native_tool_directory(tool: Tool, entered: &std::path::Path) -> Option<PathBuf> {
    choose_tool_directory(tool, entered, std::path::Path::is_dir, |title, start| {
        let mut dialog = rfd::FileDialog::new().set_title(title);
        if let Some(start) = start {
            dialog = dialog.set_directory(start);
        }
        dialog.pick_folder()
    })
}

fn prepare_startup_pages(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    theme_root: Result<PathBuf, String>,
    pick_directory: impl Fn(Tool, &std::path::Path) -> Option<PathBuf> + 'static,
) -> Rc<super::theme::ThemeSession> {
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let out = out.clone();
        ui.on_choose_directory(move || {
            if let Some(ui) = weak.upgrade() {
                let entered = PathBuf::from(ui.get_directory().as_str());
                let tool = state.borrow().tool;
                if let Some(path) = pick_directory(tool, &entered) {
                    ui.set_directory(path.display().to_string().into());
                    super::wiring::revoke_organizer_on_directory_edit(&ui, &mut state.borrow_mut());
                    // 立即撤销旧执行权，再由后台快照恢复仍匹配的计划。
                    sync_ready_after_directory(&ui, &state.borrow(), &out);
                }
            }
        });
    }
    wire_sync(ui, state, out);
    let theme = super::theme::wire(ui, state, theme_root);
    wire_md_git(ui, state, out);
    wire_markdown_converter(ui, state, out);
    wire_snap_ocr(ui, state);
    wire_settings(ui, state, out);
    wire_codeagent(ui, state);
    theme
}

pub(super) fn run_gui(
    hook: impl FnOnce(&AppWindow) + 'static,
    diagnostic: Option<std::rc::Weak<jchtools_foundation::logging::GuiGuard>>,
    #[cfg(windows)] activation: Option<jchtools_foundation::app_exit::ControlListener>,
    #[cfg(feature = "perf-tracing")] startup: &Rc<StartupPerf>,
) -> Result<()> {
    let (ui, theme_root, state) = initialize_session(
        || AppWindow::new().map_err(anyhow::Error::from),
        jchtools_foundation::app_paths::state_dir,
        #[cfg(feature = "perf-tracing")]
        startup,
    )?;
    let (channel, receiver) = control::event_channel();
    let out = EventSender::new(channel);
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_callback_wiring");
    #[cfg(feature = "perf-tracing")]
    let callback_wiring = tracing::info_span!(target: "perf", "gui_callback_wiring").entered();
    let theme = prepare_startup_pages(
        &ui,
        &state,
        &out,
        theme_root.clone(),
        pick_native_tool_directory,
    );
    let meeting = super::meeting::wire(&ui);
    #[cfg(windows)]
    let visual_transfer = super::visual_transfer::wire(&ui, Rc::clone(&state));
    wire_task_lifecycle(&ui, &state, &out);
    #[cfg(feature = "perf-tracing")]
    drop(callback_wiring);
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_page_data");
    let entry = {
        jchtools_foundation::perf_span!("gui_page_data");
        show_startup_page(
            &ui,
            jchtools_assets::app_update::activation(),
            std::env::args_os().skip(1),
        )
    };
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_event_pump_setup");
    #[cfg(feature = "perf-tracing")]
    let event_pump = tracing::info_span!(target: "perf", "gui_event_pump_setup").entered();
    let pump = Rc::new(UiPump::new(receiver, state.clone(), out.clone()));
    let driver = pump.install(&ui);
    #[cfg(feature = "perf-tracing")]
    drop(event_pump);
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_render_observer");
    // 持有页面观察对象到事件循环结束。回调仅持有弱窗口，关窗后不能复活它。
    let services = Rc::new(FirstFrameServices::new());
    let target = Rc::downgrade(&services);
    let exit_state = Rc::clone(&state);
    let weak = ui.as_weak();
    #[cfg(windows)]
    let exit_meeting = Rc::clone(&meeting);
    #[cfg(windows)]
    let (snap_commands, snap_output) = super::allocate_snap_receiver(&state)
        .ok_or_else(|| anyhow::anyhow!("截图连接已经准备"))?;
    #[cfg(windows)]
    let background = ForegroundBackground::new(state.borrow().snap_commands.as_ref()
        .ok_or_else(|| anyhow::anyhow!("截图命令通道未准备"))?.clone());
    #[cfg(windows)]
    let first_frame_background = background.clone();
    let first_frame_theme = Rc::downgrade(&theme);
    observe_first_frame(
        &ui,
        Rc::downgrade(&services.clipboard),
        #[cfg(feature = "perf-tracing")]
        startup,
        move || {
            let Some((ui, services, resume)) = prepare_first_frame(
                &weak,
                &target,
                super::exit_stopping,
                entry,
                || {
                    if let Some(log) = diagnostic.and_then(|log| log.upgrade()) {
                        log.start();
                    }
                },
                |ui| !ui.window().is_minimized() && !ui.window().is_maximized(),
                |ui| center_window(ui.window()),
            ) else {
                return;
            };
            if let Some(theme) = first_frame_theme.upgrade() {
                theme.first_frame();
            }
            #[cfg(windows)]
            super::start_snap_supervisor(snap_commands, snap_output);
            #[cfg(windows)]
            let resume = first_frame_background.first_frame(resume);
            services.start(
                FirstFrameContext {
                    ui: &ui,
                    state: &state,
                    out: &out,
                    resume,
                },
                || super::cross_clipboard::wire(&ui, theme_root),
                || {
                    #[cfg(not(windows))]
                    super::ensure_snap_supervisor(&state);
                },
                |_services| {
                    #[cfg(windows)]
                    super::file_server::wire(&ui);
                    (
                        wire_scheduled_tasks(&ui),
                        wire_system_pressure(&ui),
                        super::welink_forwarding::wire(&ui),
                        #[cfg(windows)]
                        super::red_zone_clipboard::wire(&ui),
                        #[cfg(windows)]
                        super::proxy_management::wire_proxy_management(&ui),
                        #[cfg(windows)]
                        super::app_exit::install(
                            &ui,
                            &state,
                            &_services.clipboard,
                            &exit_meeting,
                            Rc::clone(&_services.startup_worker),
                            Arc::clone(&_services.migration_cancel),
                        ),
                    )
                },
                || super::update::wire(&ui),
                |request| {
                    let output = out.clone();
                    #[cfg(windows)]
                    let background = first_frame_background.clone();
                    #[cfg(windows)]
                    let wait_for_background = request.resume;
                    spawn_startup_settings_load(
                        request,
                        #[cfg(windows)]
                        (super::app_exit::start_listener, || {
                            let _ = slint::quit_event_loop();
                        }),
                        || {
                            #[cfg(not(windows))]
                            return jchtools_xberg::xberg_runtime::resume_background();
                            #[cfg(windows)]
                            Ok(())
                        },
                        move |cancel, progress| {
                            #[cfg(windows)]
                            {
                                if wait_for_background {
                                    background.wait_for_migration(cancel, progress)
                                } else {
                                    Ok(())
                                }
                            }
                            #[cfg(not(windows))]
                            super::xberg_settings::initialize().and_then(|()| {
                                jchtools_assets::runtime_assets::migrate_bundled_runtime(cancel, progress).map(drop)
                            })
                        },
                        settings::startup_payload,
                        move |event| output.send(event).is_ok(),
                    )
                },
            );
        },
    );
    #[cfg(windows)]
    let window_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(windows)]
    let mut listener = None;
    reveal_window(
        || ui.show().map_err(anyhow::Error::from),
        || {
            #[cfg(windows)]
            if let Some(claimed) = activation {
                listener = Some(wire_activation(&ui, claimed, &background, window_closed.clone())
                    .map_err(anyhow::Error::msg)?);
            }
            Ok(())
        },
        || center_window(ui.window()),
        #[cfg(feature = "perf-tracing")]
        startup,
    )?;
    drive_event_loop(
        move || driver.run(),
        || hook(&ui),
        || slint::run_event_loop().map_err(anyhow::Error::from),
        || {
            #[cfg(windows)]
            {
                window_closed.store(true, std::sync::atomic::Ordering::Release);
                drop(listener);
            }
            services.migration_cancel.store(true, std::sync::atomic::Ordering::Release);
            // CS-20：先收回测试客户端，再等待独立后台交接，避免关窗后继续消耗额度。
            #[cfg(windows)]
            drop(visual_transfer);
            exit_state.borrow_mut().codeagent_sharing.shutdown_trial();
            drop(meeting);
            drop(services);
            #[cfg(windows)]
            background.finish();
            theme.finish();
        },
        #[cfg(feature = "perf-tracing")]
        startup,
    )
}

fn reveal_window(
    show: impl FnOnce() -> Result<()>,
    accept_activations: impl FnOnce() -> Result<()>,
    center: impl FnOnce(),
    #[cfg(feature = "perf-tracing")] startup: &StartupPerf,
) -> Result<()> {
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_window_show");
    {
        jchtools_foundation::perf_span!("gui_window_show");
        show()?;
    }
    // 实例归属不依赖绘制通知；未绘制或不产生原生绘制事件时也必须能转发唤起。
    accept_activations()?;
    {
        jchtools_foundation::perf_span!("gui_window_center");
        center();
    }
    Ok(())
}

fn drive_event_loop(
    drain: impl Fn() + 'static,
    hook: impl FnOnce(),
    run: impl FnOnce() -> Result<()>,
    close: impl FnOnce(),
    #[cfg(feature = "perf-tracing")] startup: &StartupPerf,
) -> Result<()> {
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_pre_loop_hook");
    EVENT_LOOP_DRAIN.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(drain));
    });
    {
        jchtools_foundation::perf_span!("gui_pre_loop_hook");
        hook();
    }
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("event_loop_exit_before_ready");
    let loop_result = run();
    close();
    // 退出后清掉唤醒钩子：它持有本次运行的 State 与事件通道，留着会跨运行泄漏。
    EVENT_LOOP_DRAIN.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
    // P-10：界面正常收场留痕（guard 在本函数结尾 drop 时刷盘）。
    tracing::info!(
        reason = loop_result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default(),
        "图形界面退出"
    );
    loop_result
}

#[cfg(windows)]
#[derive(PartialEq, Eq)]
enum FrameActivation {
    Pending,
    Requested,
    Shown,
}

#[cfg(windows)]
impl FrameActivation {
    fn request(&mut self) -> bool {
        if *self == Self::Shown {
            return true;
        }
        *self = Self::Requested;
        false
    }

    fn show(&mut self, normal: bool) -> bool {
        std::mem::replace(self, Self::Shown) == Self::Requested || normal
    }
}

#[cfg(windows)]
type HandoffResult = Arc<std::sync::Mutex<Option<Result<(), String>>>>;

#[cfg(windows)]
#[derive(Clone)]
struct ForegroundBackground {
    frame: Arc<std::sync::Mutex<FrameActivation>>,
    worker: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
    handoff: HandoffResult,
    snap: mpsc::Sender<super::SnapCommand>,
}

#[cfg(windows)]
impl ForegroundBackground {
    fn new(snap: mpsc::Sender<super::SnapCommand>) -> Self {
        Self {
            frame: Arc::new(std::sync::Mutex::new(FrameActivation::Pending)),
            worker: Arc::default(),
            handoff: Arc::default(),
            snap,
        }
    }

    fn first_frame(&self, normal: bool) -> bool {
        let activate = self.frame.lock().is_ok_and(|mut frame| frame.show(normal));
        if activate {
            self.start(resume_and_activate);
        }
        activate
    }

    fn normal_open(&self) {
        if self.frame.lock().is_ok_and(|mut frame| frame.request()) {
            self.start(resume_and_activate);
        }
    }

    fn start(&self, activate: impl FnOnce() -> Result<(), String> + Send + 'static) {
        let Ok(mut worker) = self.worker.lock() else { return };
        if worker.as_ref().is_some_and(|worker| !worker.is_finished()) {
            return;
        }
        let handoff = self.handoff.clone();
        let snap = self.snap.clone();
        let spawned = std::thread::Builder::new().name("background-activation".into())
            .spawn(move || {
                let result = activate().inspect_err(|error| {
                    tracing::warn!(reason = %jchtools_foundation::logging::safe_error(error), "正常前台激活未完成");
                });
                if let Ok(mut handoff) = handoff.lock() {
                    *handoff = Some(result.clone());
                }
                let _ = snap.send(super::SnapCommand::Observe(result));
            });
        match spawned {
            Ok(thread) => *worker = Some(thread),
            Err(error) => {
                tracing::warn!(%error, "无法向统一后台提交前台激活");
                if let Ok(mut handoff) = self.handoff.lock() {
                    *handoff = Some(Err(error.to_string()));
                }
            }
        }
    }

    fn finish(&self) {
        let worker = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    fn wait_for_migration(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
        progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        use jchtools_foundation::{app_exit::ControlEndpoint, background_runtime};
        use std::sync::atomic::Ordering;
        let mut last_progress = None;
        while !cancel.load(Ordering::Acquire) {
            let activated = self.handoff.lock().map_err(|_| "后台交接状态不可读")?.clone();
            if let Some(result) = activated {
                result?;
                let reply = ControlEndpoint::Background.request_with_timeout(
                    background_runtime::RUNTIME_MIGRATION_REQUEST, Duration::from_secs(3),
                )?;
                let status: background_runtime::RuntimeMigration =
                    serde_json::from_str(&reply).map_err(|_| "后台迁移状态不可读")?;
                if let Some(message) = status.progress.filter(|message| last_progress.as_ref() != Some(message)) {
                    progress(message.clone());
                    last_progress = Some(message);
                }
                if status.finished {
                    return status.error.map_or(Ok(()), Err);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("窗口已停止读取迁移状态".into())
    }
}

#[cfg(windows)]
fn resume_and_activate() -> Result<(), String> {
    jchtools_xberg::xberg_runtime::resume_background()?;
    super::activate_background()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn forwarded_normal_open_waits_for_the_first_frame_even_on_an_about_start() {
        let mut ordinary = FrameActivation::Pending;
        assert!(!ordinary.request());
        assert!(!ordinary.request());
        assert!(ordinary.show(false));
        assert!(ordinary.request());

        let mut notification = FrameActivation::Pending;
        assert!(!notification.show(false));
        assert!(notification.request());
    }

    #[cfg(windows)]
    #[test]
    fn startup_handoff_finishes_before_process_can_exit_after_closing_the_window() {
        let (snap, observed) = mpsc::channel();
        let background = ForegroundBackground::new(snap);
        let (handoff, attempted) = mpsc::channel();
        background.start(move || {
            handoff.send(()).unwrap();
            Ok(())
        });
        background.finish();
        attempted.try_recv().unwrap();
        assert!(matches!(observed.try_recv(), Ok(super::super::SnapCommand::Observe(Ok(())))));
    }

    #[test]
    fn failed_native_window_creation_never_loads_account_settings_and_new_sessions_start_pending() {
        #[cfg(feature = "perf-tracing")]
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let result = initialize_session(
            || -> Result<()> { anyhow::bail!("渲染环境不可用") },
            || panic!("无法创建窗口，不定位账号状态目录"),
            #[cfg(feature = "perf-tracing")]
            &startup,
        );
        assert!(matches!(result, Err(error) if error.to_string() == "渲染环境不可用"));
        #[cfg(feature = "perf-tracing")]
        assert_eq!(startup.stage.get(), "gui_window_create");
        let (_, _, first) = initialize_session(
            || Ok(()),
            || Ok(PathBuf::from("memory")),
            #[cfg(feature = "perf-tracing")]
            &startup,
        )
        .unwrap();
        first
            .borrow_mut()
            .invalid_rule_inputs
            .insert("容量".into(), "-1".into());
        first.borrow_mut().asset_checks = settings::AssetChecks::default();
        let (_, root, second) = initialize_session(
            || Ok(()),
            || Err("用户设置目录不可用".into()),
            #[cfg(feature = "perf-tracing")]
            &startup,
        )
        .unwrap();
        assert_eq!(
            root.unwrap_err(),
            "用户设置目录不可用",
            "主题不可读不能阻止启动主界面"
        );
        let current = second.borrow();
        assert!(current.asset_checks.restoring() && current.asset_checks.migration_pending());
        assert!(
            current.invalid_rule_inputs.is_empty(),
            "不能沿用上个会话的非法编辑草稿"
        );
    }

    #[test]
    fn starting_pages_restore_the_catalog_and_open_the_requested_view_without_enabling_assets() {
        use slint::Model as _;
        let ui = super::super::model_fixture::model();
        let (output, _input) = control::event_channel();
        let output = EventSender::new(output);
        let state = Rc::new(RefCell::new(State {
            asset_checks: settings::AssetChecks::startup_pending(),
            ..initial_state()
        }));
        state.borrow_mut().config.theme = "dark".into();
        prepare_startup_pages(
            &ui,
            &state,
            &output,
            Err("测试没有用户目录".into()),
            |_, _| panic!("打开页面不应弹出系统目录选择器"),
        );
        let args = || [std::ffi::OsString::from("--snap-ocr-settings")].into_iter();
        show_startup_page(&ui, None, std::iter::empty());
        assert_eq!(ui.get_active_page(), PageKey::Extract);
        assert!(ui.get_status().contains("需要解压的目录"));
        ui.invoke_search_tools("不存在的工具关键字".into());
        assert_eq!(ui.get_tools().row_count(), 0);
        ui.set_tool_search("用户留下的搜索词".into());
        ui.set_active_page(PageKey::Organizer);
        ui.set_error_text("旧工具的错误".into());

        assert_eq!(
            show_startup_page(&ui, Some("3.4"), args()),
            Entry::About
        );
        assert_eq!(ui.get_active_page(), PageKey::About, "已验证的更新通知优先于工具参数");
        assert!(ui.get_tool_search().is_empty());
        assert!(ui.get_error_text().is_empty());
        assert!(ui
            .get_tools()
            .iter()
            .any(|row| row.page == PageKey::SnapOcr));
        assert_eq!(ui.get_theme(), 2);

        assert_eq!(show_startup_page(&ui, None, args()), Entry::Snap);
        assert_eq!(ui.get_active_page(), PageKey::SnapOcr);
        assert!(ui.get_status().contains("配置热键"));
        assert!(!ui.get_snap_initializing() && state.borrow().snap_commands.is_none());
        assert!(state.borrow().asset_checks.restoring());

        show_startup_page(&ui, None, ["--settings".into()].into_iter());
        assert_eq!(ui.get_active_page(), PageKey::Settings);
        assert!(
            !ui.get_settings_loaded(),
            "设置快照尚未返回，不得展示已加载"
        );
    }

    #[test]
    fn first_frame_keeps_live_services_and_settings_cancellation_in_the_same_session() {
        use std::sync::atomic::Ordering;
        let ui = super::super::model_fixture::model();
        ui.set_active_page(PageKey::About);
        let state = Rc::new(RefCell::new(State {
            asset_checks: settings::AssetChecks::startup_pending(),
            ..initial_state()
        }));
        let (output, input) = control::event_channel();
        let out = EventSender::new(output);
        let owner = Rc::new(FirstFrameServices::new());
        let target = Rc::downgrade(&owner);
        let slot = Rc::downgrade(&owner.clipboard);
        let window = ui.as_weak();
        when_clipboard_ready(&slot, |_: &RefCell<Vec<PathBuf>>| {
            panic!("首帧未交接时不得处理文件")
        });
        let (window_model, services, resume) = prepare_first_frame(
            &window,
            &target,
            || false,
            Entry::About,
            || {},
            |_| true,
            |_| {},
        )
        .unwrap();
        let (continue_tx, continue_rx) = mpsc::channel();
        let worker_out = out.clone();
        services.start(
            FirstFrameContext {
                ui: &window_model,
                state: &state,
                out: &out,
                resume,
            },
            || RefCell::new(Vec::new()),
            || panic!("关于页不应启动截图后台"),
            |services| Rc::clone(&services.clipboard),
            || state.borrow_mut().settings_generation = 9,
            |request| {
                spawn_startup_settings_load(
                    request,
                    #[cfg(windows)]
                    (|| Ok(true), || panic!("关于页未发起退出")),
                    || panic!("关于页不能恢复运行引擎"),
                    move |cancel, progress| {
                        progress("正在准备运行目录".into());
                        continue_rx
                            .recv_timeout(Duration::from_secs(3))
                            .map_err(|e| e.to_string())?;
                        if cancel.load(Ordering::Acquire) {
                            return Err("运行目录迁移已取消".into());
                        }
                        Ok(())
                    },
                    || Ok(r#"{"theme":"dark"}"#.into()),
                    move |event| worker_out.send_with_wake(event, || {}).is_ok(),
                )
            },
        );
        assert!(
            matches!(input.recv_timeout(Duration::from_secs(3)), Ok(Event::Status(text)) if text == "SETTINGS_PROGRESS|9|正在准备运行目录")
        );
        when_clipboard_ready(&slot, |files| {
            files.borrow_mut().push("筛选结果.zip".into())
        });
        assert_eq!(
            services.clipboard.get().unwrap().borrow().as_slice(),
            [PathBuf::from("筛选结果.zip")],
        );
        services.migration_cancel.store(true, Ordering::Release);
        continue_tx.send(()).unwrap();
        assert!(
            matches!(input.recv_timeout(Duration::from_secs(3)), Ok(Event::Notice(text)) if text == "SETTINGS_MIGRATION_FINISHED")
        );
        let Event::Notice(result) = input.recv_timeout(Duration::from_secs(3)).unwrap() else {
            panic!("迁移取消后仍须发布设置快照")
        };
        let snapshot: serde_json::Value =
            serde_json::from_str(result.strip_prefix("SETTINGS_LOADED|9|").unwrap()).unwrap();
        assert_eq!(
            snapshot,
            serde_json::json!({"theme":"dark","status":"运行目录迁移已取消"})
        );
        services
            .startup_worker
            .borrow_mut()
            .take()
            .unwrap()
            .join()
            .unwrap();
        drop(owner);
        drop(services);
        assert!(target.upgrade().is_none());
        when_clipboard_ready(&slot, |_| panic!("已关闭的会话不得接收拖放"));
    }

    #[test]
    fn renderer_starts_services_after_render_stack_returns_and_never_twice() {
        use slint::RenderingState;
        #[cfg(feature = "perf-tracing")]
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let started = Cell::new(0);
        let pending = RefCell::new(None);
        let dispatch = once_after_frame(
            |endpoint| {
                start_deferred_services(
                    endpoint,
                    #[cfg(feature = "perf-tracing")]
                    &startup,
                    || started.set(started.get() + 1),
                )
            },
            |start, endpoint| *pending.borrow_mut() = Some((start, endpoint)),
        );

        let (_, log) = super::super::tests::record_gui_logs(|| {
            rendered_frame(
                RenderingState::BeforeRendering,
                #[cfg(feature = "perf-tracing")]
                &startup,
                |endpoint| dispatch(endpoint),
            );
            assert!(pending.borrow().is_none(), "渲染尚未开始时不得移交后台任务");
            rendered_frame(
                RenderingState::AfterRendering,
                #[cfg(feature = "perf-tracing")]
                &startup,
                |endpoint| dispatch(endpoint),
            );
            dispatch("window_occluded");
            assert_eq!(started.get(), 0, "绘制栈内不得启动后台任务");
            let (start, endpoint) = pending.borrow_mut().take().unwrap();
            start(endpoint);
            assert_eq!(started.get(), 1);
            dispatch("window_minimized");
            assert!(pending.borrow().is_none());
        });
        #[cfg(feature = "perf-tracing")]
        {
            let finishes: Vec<_> = log
                .iter()
                .filter(|event| {
                    event
                        .fields
                        .get("event")
                        .is_some_and(|name| name == "gui_startup_finished")
                })
                .collect();
            assert_eq!(finishes.len(), 1);
            assert_eq!(finishes[0].fields["endpoint"], "first_after_rendering");
            assert_eq!(finishes[0].fields["outcome"], "ok");
        }
        #[cfg(not(feature = "perf-tracing"))]
        let _ = log;
    }

    #[test]
    #[cfg(feature = "perf-tracing")]
    fn the_fallback_frame_is_reported_after_the_event_stack_returns() {
        use slint::winit_030::winit::event::WindowEvent;
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let action = Cell::new(false);
        let mut redraw = true;
        let endpoint = first_frame_fallback(&WindowEvent::RedrawRequested, &mut redraw).unwrap();
        let (_, log) = super::super::tests::record_gui_logs(|| {
            start_deferred_services(endpoint, &startup, || action.set(true));
            rendered_frame(slint::RenderingState::AfterRendering, &startup, |_| {});
        });
        assert!(action.get());
        let finishes: Vec<_> = log
            .iter()
            .filter(|event| {
                event
                    .fields
                    .get("event")
                    .is_some_and(|value| value == "gui_startup_finished")
            })
            .collect();
        assert_eq!(finishes.len(), 1, "后到的渲染事件不能改写首帧记录");
        assert_eq!(finishes[0].fields["endpoint"], "first_redraw_returned");
        assert_eq!(finishes[0].fields["outcome"], "ok");
    }

    #[test]
    #[cfg(feature = "perf-tracing")]
    fn failed_or_unrendered_startup_emits_one_explanatory_lifecycle_record() {
        for (fail, outcome, expected_endpoint) in [
            (true, "failed", "gui_window_show"),
            (false, "interrupted", "event_loop_exit_before_ready"),
        ] {
            let (result, records) = super::super::tests::record_gui_logs(|| {
                let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
                super::super::log_gui_session(
                    || {
                        reveal_window(
                            || {
                                if fail {
                                    Err(anyhow::anyhow!("无法显示窗口"))
                                } else {
                                    Ok(())
                                }
                            },
                            || Ok(()),
                            || {},
                            &startup,
                        )?;
                        drive_event_loop(|| {}, || {}, || Ok(()), || {}, &startup)
                    },
                    &startup,
                )
            });
            assert_eq!(result.is_err(), fail);
            let finished: Vec<_> = records
                .iter()
                .filter(|record| {
                    record
                        .fields
                        .get("event")
                        .is_some_and(|event| event == "gui_startup_finished")
                })
                .collect();
            assert_eq!(finished.len(), 1, "一次启动只能报告一个终结阶段");
            assert_eq!(finished[0].fields["outcome"], outcome);
            assert_eq!(finished[0].fields["endpoint"], expected_endpoint);
        }
    }

    #[test]
    fn deferred_load_reports_migration_progress_before_background_failure_and_has_a_terminal_event()
    {
        let (out, input) = control::event_channel();
        let out = EventSender::new(out);
        let (continue_tx, continue_rx) = mpsc::channel();
        let worker = spawn_startup_load(
            4,
            move |progress| {
                progress("准备运行目录".into());
                continue_rx
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|error| error.to_string())?;
                Err("迁移被拒绝".into())
            },
            || Err("配置不可读".into()),
            move |event| out.send_with_wake(event, || {}).is_ok(),
        );
        assert!(
            matches!(input.recv_timeout(Duration::from_secs(3)), Ok(Event::Status(text)) if text == "SETTINGS_PROGRESS|4|准备运行目录")
        );
        assert!(
            matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "迁移未完成不能报告终态"
        );
        continue_tx.send(()).unwrap();
        assert!(
            matches!(input.recv_timeout(Duration::from_secs(3)), Ok(Event::Notice(text)) if text == "SETTINGS_MIGRATION_FINISHED")
        );
        assert!(
            matches!(input.recv_timeout(Duration::from_secs(3)), Ok(Event::Error(text)) if text == "SETTINGS_LOAD_ERR|4|配置不可读")
        );
        worker.join().unwrap();
    }

    #[test]
    fn window_display_and_activation_failures_abort_before_positioning() {
        #[cfg(feature = "perf-tracing")]
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let centered = Cell::new(false);
        for (show_ok, activation_ok, expected) in [
            (false, false, "桌面拒绝显示"),
            (true, false, "唤起通道不可用"),
            (true, true, ""),
        ] {
            let shown = Cell::new(false);
            let active = Cell::new(false);
            let result = reveal_window(
                || {
                    if !show_ok {
                        anyhow::bail!("桌面拒绝显示");
                    }
                    shown.set(true);
                    Ok(())
                },
                || {
                    assert!(shown.get(), "没有可见窗口时不接受唤起");
                    if !activation_ok {
                        anyhow::bail!("唤起通道不可用");
                    }
                    active.set(true);
                    Ok(())
                },
                || {
                    assert!(shown.get() && active.get(), "未就绪的窗口不能重定位");
                    centered.set(true);
                },
                #[cfg(feature = "perf-tracing")]
                &startup,
            );
            if activation_ok {
                result.unwrap();
                assert!(centered.get());
            } else {
                assert_eq!(result.unwrap_err().to_string(), expected);
                assert!(!centered.get());
                assert!(!active.get());
            }
        }
    }

    #[test]
    fn pre_loop_wakes_are_delivered_and_error_teardown_does_not_leave_an_old_pump() {
        use std::sync::atomic::AtomicBool;
        #[cfg(feature = "perf-tracing")]
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let queued = AtomicBool::new(false);
        let first_view = Rc::new(RefCell::new(Vec::new()));
        let first_weak = Rc::downgrade(&first_view);
        let waiting_output = Rc::new(RefCell::new(VecDeque::from([
            "已恢复设置",
            "最新任务已结束",
        ])));
        let result = drive_event_loop(
            {
                let view = first_view.clone();
                let waiting_output = waiting_output.clone();
                move || {
                    view.borrow_mut()
                        .extend(waiting_output.borrow_mut().drain(..))
                }
            },
            || {
                super::super::drain_events(&queued);
                assert_eq!(
                    *first_weak.upgrade().unwrap().borrow(),
                    ["已恢复设置", "最新任务已结束"]
                );
            },
            || anyhow::bail!("图形运行库已断开"),
            || drop(first_view),
            #[cfg(feature = "perf-tracing")]
            &startup,
        );
        assert_eq!(result.unwrap_err().to_string(), "图形运行库已断开");
        assert!(
            first_weak.upgrade().is_none(),
            "故障退出后旧页面不再被事件泵持有"
        );
        waiting_output
            .borrow_mut()
            .push_back("旧会话后来到达的结果");
        super::super::drain_events(&queued);
        assert_eq!(
            waiting_output.borrow().front(),
            Some(&"旧会话后来到达的结果")
        );
        let next_view = Rc::new(Cell::new(false));
        drive_event_loop(
            {
                let view = next_view.clone();
                move || view.set(true)
            },
            || {},
            || {
                super::super::drain_events(&queued);
                assert!(next_view.get());
                Ok(())
            },
            || {},
            #[cfg(feature = "perf-tracing")]
            &startup,
        )
        .unwrap();
        assert_eq!(
            waiting_output.borrow().front(),
            Some(&"旧会话后来到达的结果")
        );
    }

    #[cfg(windows)]
    #[test]
    fn notification_opens_the_wizard_without_changing_window_visibility_or_page() {
        let activation = || Activation {
            entry: Entry::About,
            update: Some("3.4".into()),
        };
        let ui = super::super::model_fixture::model();
        let (channel, _receiver) = control::event_channel();
        let state = Rc::new(RefCell::new(State {
            asset_checks: settings::AssetChecks::startup_pending(),
            ..initial_state()
        }));
        prepare_startup_pages(
            &ui,
            &state,
            &EventSender::new(channel),
            Err("测试没有用户目录".into()),
            |_, _| panic!("唤起通知不打开目录选择器"),
        );
        ui.set_active_page(PageKey::Extract);
        let installed = RefCell::new(None);
        apply_activation(
            activation(),
            false,
            |_| panic!("安装通知不切换当前页面"),
            || panic!("无需查询主窗口可见性"),
            || -> Result<(), &str> { panic!("无需显示主窗口") },
            || panic!("无需聚焦主窗口"),
            |version| *installed.borrow_mut() = Some(version),
        ).unwrap();
        assert_eq!(installed.into_inner().as_deref(), Some("3.4"));
        assert_eq!(ui.get_active_page(), PageKey::Extract);
        apply_activation(
            activation(),
            true,
            |_| panic!("退出中不能更换页面"),
            || panic!("退出中不查询窗口"),
            || -> Result<(), &str> { panic!("退出中不能恢复窗口") },
            || panic!("退出中不能聚焦窗口"),
            |_| panic!("退出中不能安装"),
        ).unwrap_err();
        ui.set_active_page(PageKey::About);
        apply_activation(
            Activation {
                entry: Entry::Extract,
                update: None,
            },
            false,
            |_| panic!("普通唤起不能重置当前页面"),
            || true,
            || -> Result<(), &str> { panic!("已经可见") },
            || {
                assert_eq!(ui.get_active_page(), PageKey::About);
            },
            |_| panic!("普通唤起不能安装"),
        ).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn closed_or_failed_window_cannot_acknowledge_an_open() {
        let open = || Activation { entry: Entry::Extract, update: None };
        assert!(apply_activation(open(), true, |_| panic!("已关窗"), || panic!("已关窗"),
            || Ok::<_, &str>(()), || panic!("已关窗"), |_| panic!("非更新")).is_err());
        assert_eq!(
            apply_activation(open(), false, |_| panic!("保持页面"), || false,
                || Err("桌面拒绝显示"), || panic!("未显示不能聚焦"), |_| panic!("非更新")),
            Err("桌面拒绝显示".into())
        );
    }

    #[test]
    #[cfg(windows)]
    fn tray_open_restores_hidden_window_before_focusing_without_changing_page() {
        let actions = RefCell::new(Vec::new());
        let response = receive_activation(
            "open",
            || false,
            || Ok(false),
            |_| panic!("托盘打开主界面不触发更新"),
            |activation| {
                apply_activation(
                    activation,
                    false,
                    |_| panic!("恢复主界面应保留当前页面和草稿"),
                    || false,
                    || {
                        actions.borrow_mut().push("show");
                        Ok::<_, &str>(())
                    },
                    || actions.borrow_mut().push("focus"),
                    |_| panic!("打开主界面不得安装"),
                )
            },
        );
        assert_eq!(response, Ok(String::new()));
        assert_eq!(actions.into_inner(), ["show", "focus"]);
    }

    #[test]
    #[cfg(windows)]
    fn activation_before_window_use_propagates_listener_and_shutdown_failures() {
        let result = receive_activation(
            "update:notice",
            || true,
            || panic!("已暂停时无需追查退出令牌"),
            |_| panic!("退出过程中不能接受通知"),
            |_| panic!("退出过程中不能唤起窗口"),
        );
        assert_eq!(result.unwrap_err(), "秒启工具箱正在退出");
        let result = receive_activation(
            "open",
            || false,
            || Err("退出状态不可读".into()),
            |_| panic!("不是更新通知"),
            |_| panic!("无法核实退出状态不能调度唤起"),
        );
        assert_eq!(result.unwrap_err(), "退出状态不可读");
        let result = receive_activation(
            "update:notice",
            || false,
            || Ok(false),
            |_| Ok(Some("3.4".into())),
            |_| Err("工具箱主窗口已经关闭".into()),
        );
        assert_eq!(result.unwrap_err(), "工具箱主窗口已经关闭");

        let ui = super::super::model_fixture::model();
        let (channel, _receiver) = control::event_channel();
        let state = Rc::new(RefCell::new(State {
            asset_checks: settings::AssetChecks::startup_pending(),
            ..initial_state()
        }));
        prepare_startup_pages(
            &ui,
            &state,
            &EventSender::new(channel),
            Err("测试没有用户目录".into()),
            |_, _| panic!("唤起通知不打开目录选择器"),
        );
        ui.set_active_page(PageKey::About);
        let result = receive_activation(
            "snap",
            || false,
            || Ok(false),
            |_| panic!("不是更新通知"),
            |request| {
                apply_activation(
                    request,
                    false,
                    |page| ui.invoke_navigation(page),
                    || true,
                    || -> Result<(), &str> { panic!("窗口已经可见") },
                    || {},
                    |_| panic!("打开截图页不能安装更新"),
                )
            },
        );
        assert_eq!(result, Ok(String::new()));
        assert_eq!(ui.get_active_page(), PageKey::SnapOcr);
        assert!(
            state.borrow().snap_commands.is_none(),
            "仍在恢复时不能启动截图后台"
        );
    }

    #[test]
    fn late_first_frame_cannot_revive_a_failed_or_stopping_session() {
        let ui = super::super::model_fixture::model();
        let window = ui.as_weak();
        let owner = Rc::new(FirstFrameServices::<(), ()>::new());
        let target = Rc::downgrade(&owner);
        assert!(prepare_first_frame(
            &window,
            &target,
            || true,
            Entry::Snap,
            || panic!("关闭后不能启动诊断"),
            |_| panic!("关闭后不查询窗口状态"),
            |_| panic!("关闭后不能移动窗口"),
        )
        .is_none());
        let frame = prepare_first_frame(
            &window,
            &target,
            || false,
            Entry::Snap,
            || {},
            |_| false,
            |_| panic!("最小化或最大化窗口不能重定位"),
        );
        assert!(frame.is_some_and(|(_, _, resume)| resume));

        #[cfg(feature = "perf-tracing")]
        let startup = StartupPerf::new(Instant::now(), tracing::Span::none());
        let failure = (move || {
            let _owner = owner;
            reveal_window(
                || anyhow::bail!("无法显示窗口"),
                || panic!("没有窗口不能接受唤起"),
                || panic!("没有窗口不能定位"),
                #[cfg(feature = "perf-tracing")]
                &startup,
            )
        })();
        assert_eq!(failure.unwrap_err().to_string(), "无法显示窗口");

        assert!(prepare_first_frame(
            &window,
            &target,
            || panic!("失败的会话不能检查退出状态"),
            Entry::Snap,
            || panic!("失败的会话不能重启诊断"),
            |_| panic!("失败的会话不能查询窗口状态"),
            |_| panic!("失败的会话不能移动窗口"),
        )
        .is_none());
        assert!(
            target.upgrade().is_none(),
            "显示失败不能保留剪贴板与页面观察者"
        );
    }

    #[test]
    fn choosing_a_directory_is_cancel_safe_and_does_not_overwrite_running_task_feedback() {
        let ui = super::super::model_fixture::model();
        let (output, _input) = control::event_channel();
        let state = Rc::new(RefCell::new(initial_state()));
        state.borrow_mut().tool = Tool::Extract;
        ui.set_directory("current".into());
        ui.set_busy(true); // 忙碌时实际处理只失效待检结果，不启动目录 worker。
        ui.set_status("正在解压当前批次".into());

        let choices = RefCell::new([None, Some(PathBuf::from("next"))].into_iter());
        prepare_startup_pages(
            &ui,
            &state,
            &EventSender::new(output),
            Err("测试没有用户目录".into()),
            move |tool, entered| {
                choose_tool_directory(
                    tool,
                    entered,
                    |_| true,
                    |title, start| {
                        assert_eq!(title, "选择需要解压的目录");
                        assert_eq!(start, Some(std::path::Path::new("current")));
                        choices.borrow_mut().next().unwrap()
                    },
                )
            },
        );
        let generation = state.borrow().idle_directory_generation.get();
        ui.invoke_choose_directory();
        assert_eq!(ui.get_directory().as_str(), "current");
        assert_eq!(
            state.borrow().idle_directory_generation.get(),
            generation,
            "取消不应丢弃当前目录的预检"
        );
        ui.invoke_choose_directory();
        assert_eq!(ui.get_directory().as_str(), "next");
        assert!(
            state.borrow().idle_directory_generation.get() > generation,
            "旧目录的预检不得更新新目录"
        );
        assert_eq!(ui.get_status().as_str(), "正在解压当前批次");
    }

    #[test]
    fn frame_event_delivers_dropped_files_only_while_accepting_input() {
        use slint::winit_030::{winit::event::WindowEvent, EventResult};
        let mut redraw = true;
        let path = PathBuf::from("input.zip");
        let event = WindowEvent::DroppedFile(path.clone());
        let accepted = RefCell::new(None);
        for paused in [true, false] {
            let result = frame_window_event(
                &event,
                paused,
                &mut redraw,
                |_| panic!("拖放不形成首帧"),
                |path| *accepted.borrow_mut() = Some(path.to_owned()),
                || panic!("拖放不改变主题"),
            );
            if paused {
                assert!(matches!(result, EventResult::PreventDefault));
                assert!(accepted.borrow().is_none());
            } else {
                assert!(matches!(result, EventResult::Propagate));
                assert_eq!(accepted.borrow().as_ref(), Some(&path));
            }
        }
        let theme = WindowEvent::ThemeChanged(slint::winit_030::winit::window::Theme::Dark);
        let applied = Cell::new(None);
        for preference in [1, 0] {
            frame_window_event(
                &theme,
                true,
                &mut redraw,
                |_| panic!("主题事件不形成首帧"),
                |_| panic!("不是拖放事件"),
                || refresh_followed_theme(preference, || true, |dark| applied.set(Some(dark))),
            );
            assert_eq!(applied.get(), (preference == 0).then_some(true));
        }
    }

    #[cfg(windows)]
    #[test]
    fn activation_routes_verified_updates_and_refuses_stale_or_late_requests() {
        for (message, entry) in [
            ("open", Entry::Extract),
            ("about", Entry::About),
            ("settings", Entry::Settings),
            ("snap", Entry::Snap),
        ] {
            let request =
                parse_activation(message, || Ok(false), |_| panic!("普通唤起不应验证通知"))
                    .unwrap();
            assert_eq!(request.entry, entry);
            assert!(request.update.is_none());
        }
        let update = parse_activation(
            "update:welcome",
            || Ok(false),
            |uri| Ok((uri == "welcome").then(|| "2.0".into())),
        )
        .unwrap();
        assert_eq!(update.entry, Entry::About);
        assert_eq!(update.update.as_deref(), Some("2.0"));
        for (message, exiting, error) in [
            ("update:welcome", false, "更新通知已失效"),
            ("unknown", false, "无法识别要打开的工具箱页面"),
            ("update:welcome", true, "秒启工具箱正在退出"),
        ] {
            assert_eq!(
                parse_activation(
                    message,
                    || Ok(exiting),
                    |_| {
                        assert!(!exiting);
                        Ok(None)
                    }
                )
                .err()
                .as_deref(),
                Some(error)
            );
        }
    }

    #[test]
    fn unsupported_renderer_hands_off_once_and_exit_allows_rendering_not_input() {
        use slint::winit_030::winit::{dpi::PhysicalSize, event::WindowEvent};
        let scheduled = Cell::new(None);
        let dispatch = once_after_frame(
            |endpoint| scheduled.set(Some(endpoint)),
            |start, endpoint| start(endpoint),
        );
        let mut software_redraw = true;
        for event in [
            WindowEvent::Resized(PhysicalSize::new(800, 600)),
            WindowEvent::Occluded(false),
        ] {
            assert!(first_frame_fallback(&event, &mut software_redraw).is_none());
        }
        let event = WindowEvent::RedrawRequested;
        assert!(!blocks_input_during_exit(&event));
        dispatch(first_frame_fallback(&event, &mut software_redraw).unwrap());
        assert!(first_frame_fallback(&event, &mut software_redraw).is_none());
        let minimize = WindowEvent::Resized(PhysicalSize::new(800, 0));
        dispatch(first_frame_fallback(&minimize, &mut software_redraw).unwrap());
        dispatch(first_frame_fallback(&WindowEvent::Occluded(true), &mut software_redraw).unwrap());
        assert_eq!(scheduled.get(), Some("first_redraw_returned"));
        assert!(blocks_input_during_exit(&WindowEvent::DroppedFile(
            PathBuf::from("input.txt")
        )));
    }

    #[test]
    fn startup_notifies_migration_end_before_snapshot_and_preserves_failure_detail() {
        let events = RefCell::new(Vec::new());
        load_startup_settings(
            7,
            |progress| {
                progress("迁移中".into());
                Err("迁移未完成".into())
            },
            || {
                assert!(
                    matches!(events.borrow().last(), Some(Event::Notice(text)) if text == "SETTINGS_MIGRATION_FINISHED")
                );
                Ok(r#"{"theme":"system"}"#.into())
            },
            |event| {
                events.borrow_mut().push(event);
                true
            },
        );
        let events = events.into_inner();
        assert!(matches!(&events[0], Event::Status(text) if text == "SETTINGS_PROGRESS|7|迁移中"));
        let Event::Notice(loaded) = &events[2] else {
            panic!("迁移失败不应阻止配置快照")
        };
        let payload: serde_json::Value =
            serde_json::from_str(loaded.strip_prefix("SETTINGS_LOADED|7|").unwrap()).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"theme": "system", "status": "迁移未完成"})
        );
    }

    #[test]
    fn about_does_not_launch_the_ocr_background_and_failed_resume_does_not_migrate() {
        assert_eq!(
            restore_startup_runtime(
                false,
                #[cfg(windows)]
                || Ok(true),
                #[cfg(windows)]
                || panic!("没有退出请求"),
                || panic!("关于页不启动后台"),
                || Err("运行目录正在迁移".into()),
            ),
            Err("运行目录正在迁移".into())
        );
        assert_eq!(
            restore_startup_runtime(
                true,
                #[cfg(windows)]
                || Err("托盘通道不可用".into()),
                #[cfg(windows)]
                || panic!("托盘通道不可用时仍可使用主窗口"),
                || Err("后台无法恢复".into()),
                || panic!("恢复失败后不启动目录迁移"),
            ),
            Err("后台无法恢复".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn exit_request_before_startup_migration_quits_without_resuming_background() {
        let quit = Cell::new(false);
        assert_eq!(
            restore_startup_runtime(
                true,
                || Ok(false),
                || quit.set(true),
                || panic!("退出请求可能正在收尾，不能恢复后台"),
                || panic!("退出中不能开始迁移"),
            ),
            Err("工具箱正在退出".into())
        );
        assert!(quit.get());
    }

    #[test]
    fn startup_snapshot_errors_do_not_leave_migration_or_settings_pending() {
        for (snapshot, expected) in [
            (Err("无法读取配置".to_owned()), "无法读取配置"),
            (Ok("{".into()), "无法读取设置状态"),
        ] {
            let mut events = Vec::new();
            load_startup_settings(
                8,
                |progress| {
                    progress("迁移结束".into());
                    Ok(())
                },
                || snapshot,
                |event| {
                    events.push(event);
                    true
                },
            );
            assert!(
                matches!(&events[1], Event::Notice(text) if text == "SETTINGS_MIGRATION_FINISHED")
            );
            assert!(
                matches!(&events[2], Event::Error(text) if text.starts_with("SETTINGS_LOAD_ERR|8|") && text.contains(expected))
            );
        }

        let mut events = Vec::new();
        load_startup_settings(
            9,
            |_| Ok(()),
            || Ok(r#"{"status":"配置正常"}"#.into()),
            |event| {
                events.push(event);
                true
            },
        );
        assert!(
            matches!(&events[1], Event::Notice(text) if text == r#"SETTINGS_LOADED|9|{"status":"配置正常"}"#)
        );
    }
}
