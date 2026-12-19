//! GUI 运行入口的装配主体：initial_state 与 run_gui（自 gui.rs 拆分）。
#[cfg(test)]
use super::ReviewRemediationHooks;
use super::{
    apply_theme, center_window, control, markdown_assets, mpsc, registry, reset_tool_list,
    settings, sync_ready_after_directory, system_dark, wire_codeagent, wire_markdown_converter,
    wire_md_git, wire_scheduled_tasks, wire_settings, wire_snap_ocr, wire_sync,
    wire_system_pressure, wire_task_lifecycle, AppWindow, Arc, Cell, ComponentHandle, Config,
    ConvertCounts, Duration, EngineTestOverrides, Event, EventSender, HashMap, IdleDirectoryQueue,
    Instant, PathBuf, PlanLoadSync, Rc, RefCell, Result, RuntimeMode, State, Tool, UiPump,
    VecDeque, EVENT_LOOP_DRAIN,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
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
fn wire_activation(
    ui: &AppWindow,
    listener: jchtools_foundation::app_exit::ControlListener,
) -> Result<(), String> {
    use slint::winit_030::WinitWindowAccessor;
    let weak = ui.as_weak();
    listener.start(move |message| {
        if super::exit_paused() || jchtools_foundation::app_exit::exiting()? {
            return Err("秒启工具箱正在退出".into());
        }
        let version = if let Some(uri) = message.strip_prefix("update:") {
            Some(jchtools_assets::app_update::verify_activation(uri).ok_or("更新通知已失效")?)
        } else if matches!(message.as_str(), "open" | "about" | "settings" | "snap") {
            None
        } else {
            return Err("无法识别要打开的工具箱页面".into());
        };
        weak.upgrade_in_event_loop(move |ui| {
            if super::exit_stopping() {
                return;
            }
            match (version.as_deref(), message.as_str()) {
                (Some(_), _) | (_, "about") => ui.invoke_navigation(1),
                (_, "settings") => ui.invoke_navigation(7),
                (_, "snap") => ui.invoke_select_tool("snap-ocr".into()),
                _ => {}
            }
            if !ui.window().is_visible() {
                if let Err(error) = ui.show() {
                    tracing::warn!(%error, "无法显示已运行的主窗口");
                    return;
                }
            }
            super::cross_clipboard::restore_hidden_window(&ui);
            ui.window().set_minimized(false);
            let _ = ui
                .window()
                .with_winit_window(|window| window.focus_window());
            if let Some(version) = version.filter(|version| !version.is_empty()) {
                ui.invoke_update_install(version.into());
            }
        })
        .map_err(|_| "工具箱主窗口已经关闭")?;
        Ok(String::new())
    })
}

impl Entry {
    fn from_args(mut args: impl Iterator<Item = std::ffi::OsString>) -> Self {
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

    fn open(self, ui: &AppWindow, state: &RefCell<State>) {
        match self {
            Self::Settings | Self::About => {
                reset_tool_list(ui);
                apply_theme(ui, &state.borrow());
                ui.invoke_navigation(if self == Self::About { 1 } else { 7 });
            }
            Self::Extract => ui.invoke_select_tool("recursive-extract".into()),
            Self::Snap => ui.invoke_select_tool("snap-ocr".into()),
        }
    }
}

/// 只接受首个可用信号，后续重绘和最小化不重复发起服务。
fn once_after_frame(start: impl FnOnce(&'static str) + 'static) -> impl Fn(&'static str) {
    let pending = Cell::new(Some(start));
    move |endpoint| {
        if let Some(start) = pending.take() {
            slint::Timer::single_shot(Duration::ZERO, move || start(endpoint));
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
    use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};

    let dispatch = Rc::new(once_after_frame({
        #[cfg(feature = "perf-tracing")]
        let perf = startup.clone();
        move |endpoint| {
            #[cfg(feature = "perf-tracing")]
            if endpoint != "first_after_rendering" {
                perf.finish("ok", endpoint);
            }
            #[cfg(not(feature = "perf-tracing"))]
            let _ = endpoint;
            start();
        }
    }));
    #[cfg(feature = "perf-tracing")]
    let perf = startup.clone();
    let rendered = dispatch.clone();
    let supported = ui
        .window()
        .set_rendering_notifier(move |state, _| {
            if matches!(state, slint::RenderingState::AfterRendering) {
                #[cfg(feature = "perf-tracing")]
                perf.finish("ok", "first_after_rendering");
                rendered("first_after_rendering");
            }
        })
        .is_ok();
    #[cfg(feature = "perf-tracing")]
    tracing::info!(target: "perf", event = "gui_startup_render_observer", supported);

    let weak = ui.as_weak();
    let mut redraw = !supported;
    ui.window().on_winit_window_event(move |_, event| {
        if super::exit_paused()
            && matches!(
                event,
                WindowEvent::KeyboardInput { .. }
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::MouseWheel { .. }
                    | WindowEvent::Touch(_)
                    | WindowEvent::Ime(_)
                    | WindowEvent::DroppedFile(_)
            )
        {
            return EventResult::PreventDefault;
        }
        match event {
            // Winit 的事件过滤器先于同步 draw 调用；等本次事件处理完成再交接。
            WindowEvent::RedrawRequested if redraw => {
                redraw = false;
                dispatch("first_redraw_returned");
            }
            WindowEvent::Occluded(true) => dispatch("window_occluded"),
            WindowEvent::DroppedFile(path) => {
                if let Some(slot) = clipboard.upgrade() {
                    if let Some(controller) = slot.get() {
                        controller.drop_file(path);
                    }
                }
            }
            WindowEvent::Resized(size) if size.width == 0 || size.height == 0 => {
                dispatch("window_minimized");
            }
            WindowEvent::ThemeChanged(_) => {
                if let Some(ui) = weak.upgrade() {
                    if ui.get_theme() == 0 {
                        ui.set_system_dark(system_dark());
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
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
        #[cfg(test)]
        settings_download: None,
        #[cfg(test)]
        review_remediation: ReviewRemediationHooks::default(),
        engine_overrides: None,
        plan_load: Arc::new(PlanLoadSync::default()),
        readiness_status_pending: Cell::new(false),
        idle_directory_generation: Cell::new(0),
        idle_directory_queue: Arc::new(std::sync::Mutex::new(IdleDirectoryQueue::default())),
        idle_directory_sender,
        idle_directory_receiver: RefCell::new(idle_directory_receiver),
        extract_task: None,
        fail_page: 0,
        fail_page_starts: vec![0],
        fail_gen: 0,
        fail_sender,
        fail_receiver: RefCell::new(fail_receiver),
        extract_generation: 0,
        snap_init_cancel: None,
        snap_generation: 0,
        snap_commands: None,
        snap_foreground_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        snap_sender,
        snap_receiver: RefCell::new(snap_receiver),
        codeagent_observer: None,
        codeagent_sharing: super::codeagent_sharing::SharingUi::default(),
    }
}

/// 首屏交接后恢复后台并迁移目录，再允许截图服务启动和自动预热。
pub(super) fn spawn_startup_settings_load(
    out: EventSender,
    settings_generation: u64,
    restore_runtime: impl FnOnce(&mut dyn FnMut(String)) -> Result<(), String> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    jchtools_foundation::perf_span!("gui_startup_settings_dispatch");
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        jchtools_foundation::perf_span!("gui_startup_settings_load");
        // S1-01：启动快照用独立前缀，界面侧不把它当设置操作终态（不清标志、
        // 不消费 close_after），避免迟到快照在任务运行中提前退出或抹掉初始化状态。
        let mut migration_status = None;
        let migration = {
            jchtools_foundation::perf_span!("gui_startup_runtime_migration");
            restore_runtime(&mut |message| {
                let _ = out.send(Event::Status(format!(
                    "SETTINGS_PROGRESS|{settings_generation}|{message}"
                )));
                migration_status = Some(message);
            })
        };
        // 只等迁移结束，不要求迁移或快照读取成功：托盘及截图复制不依赖 OCR。
        let _ = out.send(Event::Notice("SETTINGS_MIGRATION_FINISHED".into()));
        #[cfg(feature = "perf-tracing")]
        let migration_ok = migration.is_ok();
        let result = {
            jchtools_foundation::perf_span!("gui_startup_settings_snapshot");
            settings::startup_payload()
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
            Ok(payload) => {
                Event::Notice(format!("SETTINGS_LOADED|{settings_generation}|{payload}"))
            }
            Err(error) => Event::Error(format!("SETTINGS_LOAD_ERR|{settings_generation}|{error}")),
        };
        let delivered = out.send(event);
        #[cfg(feature = "perf-tracing")]
        tracing::info!(
            target: "perf",
            event = "gui_startup_settings_delivered",
            generation = settings_generation,
            delivered = delivered.is_ok(),
        );
        let _ = delivered;
    })
}

pub(super) fn run_gui(
    hook: impl FnOnce(&AppWindow) + 'static,
    overrides: Option<EngineTestOverrides>,
    diagnostic: Option<std::rc::Weak<jchtools_foundation::logging::GuiGuard>>,
    #[cfg(windows)] activation: Option<jchtools_foundation::app_exit::ControlListener>,
    #[cfg(feature = "perf-tracing")] startup: &Rc<StartupPerf>,
) -> Result<()> {
    let ui = {
        jchtools_foundation::perf_span!("gui_window_create");
        AppWindow::new()?
    };
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_initial_state");
    let isolated_test = overrides.is_some();
    let theme_root = overrides
        .as_ref()
        .map_or_else(super::xberg_settings::state_dir, |options| {
            Ok(options.state_dir.clone())
        });
    let state = Rc::new(RefCell::new(State {
        engine_overrides: overrides,
        asset_checks: settings::AssetChecks::startup_pending(),
        ..initial_state()
    }));
    let (channel, receiver) = control::event_channel();
    let out = EventSender::new(channel);
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_callback_wiring");
    #[cfg(feature = "perf-tracing")]
    let callback_wiring = tracing::info_span!(target: "perf", "gui_callback_wiring").entered();
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let out = out.clone();
        ui.on_choose_directory(move || {
            if let Some(ui) = weak.upgrade() {
                // 两个工具页共用此回调：标题按当前工具区分，不得把「整理」文案带到解压页。
                let mut dialog =
                    rfd::FileDialog::new().set_title(if state.borrow().tool == Tool::Extract {
                        "选择需要解压的目录"
                    } else {
                        "选择需要整理的目录"
                    });
                // 已经输入过目录时从这里开始，省掉用户重新导航一遍。
                let entered = PathBuf::from(ui.get_directory().as_str());
                if entered.is_dir() {
                    dialog = dialog.set_directory(&entered);
                }
                if let Some(path) = super::logged_file_dialog(
                    "选择工具目录",
                    entered.is_dir().then_some(entered.as_path()),
                    || dialog.pick_folder(),
                ) {
                    ui.set_directory(path.display().to_string().into());
                    // 立即撤销旧执行权，再由后台快照恢复仍匹配的计划。
                    sync_ready_after_directory(&ui, &state.borrow(), &out);
                }
            }
        });
    }
    wire_sync(&ui, &state, &out);
    super::theme::wire(&ui, &state, theme_root.clone());
    wire_md_git(&ui, &state, &out);
    wire_markdown_converter(&ui, &state, &out);
    wire_snap_ocr(&ui, &state);
    wire_settings(&ui, &state, &out);
    wire_codeagent(&ui, &state);
    let meeting = super::meeting::wire(&ui);
    wire_task_lifecycle(&ui, &state, &out);
    #[cfg(feature = "perf-tracing")]
    drop(callback_wiring);
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_page_data");
    let entry = {
        jchtools_foundation::perf_span!("gui_page_data");
        ui.set_tool_count(i32::try_from(registry::tools().len()).unwrap_or(i32::MAX));
        let entry = if jchtools_assets::app_update::activation().is_some() {
            Entry::About
        } else {
            Entry::from_args(std::env::args_os().skip(1))
        };
        entry.open(&ui, &state);
        entry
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
    let observers = Rc::new(std::cell::OnceCell::new());
    let target = Rc::downgrade(&observers);
    let exit_state = Rc::clone(&state);
    let weak = ui.as_weak();
    let clipboard = Rc::new(std::cell::OnceCell::new());
    let clipboard_target = Rc::downgrade(&clipboard);
    let startup_worker = Rc::new(RefCell::new(None));
    let startup_worker_target = Rc::clone(&startup_worker);
    let migration_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let migration_cancel_target = Arc::clone(&migration_cancel);
    #[cfg(windows)]
    let exit_meeting = Rc::clone(&meeting);
    observe_first_frame(
        &ui,
        Rc::downgrade(&clipboard),
        #[cfg(feature = "perf-tracing")]
        startup,
        move || {
            let (Some(ui), Some(target)) = (weak.upgrade(), target.upgrade()) else {
                return;
            };
            if super::exit_stopping() {
                return;
            }
            if let Some(log) = diagnostic.and_then(|log| log.upgrade()) {
                log.start();
            }
            // 初次映射后 Windows 可能重置窗口位置，仅在实际偏移时纠正。
            if !ui.window().is_minimized() && !ui.window().is_maximized() {
                center_window(ui.window());
            }
            let Some(slot) = clipboard_target.upgrade() else {
                return;
            };
            let controller = slot.get_or_init(|| super::cross_clipboard::wire(&ui, theme_root));
            if !isolated_test {
                if entry != Entry::About {
                    super::ensure_snap_supervisor(&state);
                }
                target.get_or_init(|| {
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
                            &slot,
                            &exit_meeting,
                            startup_worker,
                            migration_cancel,
                        ),
                    )
                });
                dispatch_center_check(jchtools_codeagent::sharing::start_center_if_local);
                super::update::wire(&ui, &state, Rc::downgrade(controller));
            }
            let resume = entry != Entry::About;
            *startup_worker_target.borrow_mut() = Some(spawn_startup_settings_load(
                out.clone(),
                state.borrow().settings_generation,
                move |progress| {
                    #[cfg(windows)]
                    if !isolated_test {
                        match super::app_exit::start_listener() {
                            Ok(true) => (),
                            Ok(false) => {
                                let _ = slint::quit_event_loop();
                                return Err("工具箱正在退出".into());
                            }
                            Err(error) => {
                                tracing::warn!(%error, "托盘退出通道不可用，主界面仍可独立使用")
                            }
                        }
                    }
                    if resume {
                        jchtools_xberg::xberg_runtime::resume_background()?;
                    }
                    markdown_assets::migrate_bundled_runtime(&migration_cancel_target, progress)
                        .map(|_| ())
                },
            ));
            settings::page_changed(&ui, &state, &out);
        },
    );
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_window_show");
    {
        jchtools_foundation::perf_span!("gui_window_show");
        ui.show()?;
    }
    // 实例归属不依赖绘制通知；未绘制或不产生原生绘制事件时也必须能转发唤起。
    #[cfg(windows)]
    if let Some(listener) = activation {
        wire_activation(&ui, listener).map_err(anyhow::Error::msg)?;
    }
    {
        jchtools_foundation::perf_span!("gui_window_center");
        center_window(ui.window());
    }
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("gui_pre_loop_hook");
    EVENT_LOOP_DRAIN.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(move || driver.run()));
    });
    {
        jchtools_foundation::perf_span!("gui_pre_loop_hook");
        hook(&ui);
    }
    #[cfg(feature = "perf-tracing")]
    startup.stage.set("event_loop_exit_before_ready");
    let loop_result = slint::run_event_loop();
    // CS-20：先收回测试客户端，再等待独立后台交接，避免关窗后继续消耗额度。
    exit_state.borrow_mut().codeagent_sharing.shutdown_trial();
    drop(meeting);
    drop(clipboard);
    drop(observers);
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
    loop_result?;
    Ok(())
}

fn dispatch_center_check(check: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new()
        .name("codeagent-startup".into())
        .spawn(check)
    {
        tracing::warn!(%error, "无法启动中心地址检查线程");
    }
}

/// H-09：首屏不能依赖异步配置完成，直达设置时也不应先进入截图或解压。
#[test]
fn startup_entries_work_before_settings_arrive() {
    use slint::Model;
    for (args, screen, id) in [
        (vec![], 2, "recursive-extract"),
        (vec!["--snap-ocr-settings"], 6, "snap-ocr"),
        (vec!["--settings"], 7, ""),
        (vec!["--settings", "--snap-ocr-settings"], 7, ""),
        (vec!["--update-about"], 1, ""),
        (vec!["--update-about", "0.4.0"], 2, "recursive-extract"),
    ] {
        super::gui_tests::with_gui(move |app| {
            app.state.borrow_mut().asset_checks = settings::AssetChecks::startup_pending();
            let ui = &app.ui;
            Entry::from_args(args.into_iter().map(Into::into)).open(ui, &app.state);
            assert_eq!(ui.get_screen(), screen);
            assert_eq!(ui.get_active_tool_id(), id);
            assert_eq!(ui.get_tools().row_count(), registry::tools().len());
            assert_eq!(ui.get_theme(), 1);
            assert!(app.state.borrow().snap_commands.is_none());
            assert!(!ui.get_settings_loaded());
            ui.invoke_select_tool("recursive-extract".into());
            assert_eq!(ui.get_rules().row_count(), 0);
            ui.invoke_toggle_advanced(true);
            assert!(ui.get_rules().iter().any(|rule| rule.key == "max_depth"));
            ui.invoke_select_tool("directory-organizer".into());
            assert!(ui
                .get_rules()
                .iter()
                .any(|rule| rule.key == "dedup_same_name"));
        })
        .unwrap();
    }
}

/// H-09：不在绘制栈内启动；重复通知只交接一次，未显示就退出不留任务。
#[test]
fn startup_handoff_runs_once_outside_paint() {
    super::gui_tests::with_gui(|_| {
        for signal in [
            "first_after_rendering",
            "first_redraw_returned",
            "window_minimized",
            "window_occluded",
        ] {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let observed = calls.clone();
            let ready = once_after_frame(move |endpoint| observed.borrow_mut().push(endpoint));
            ready(signal);
            ready("first_after_rendering");
            assert!(calls.borrow().is_empty());
            slint::platform::update_timers_and_animations();
            ready("window_minimized");
            slint::platform::update_timers_and_animations();
            assert_eq!(*calls.borrow(), [signal]);
        }
        drop(once_after_frame(|_| panic!("未显示窗口不得触发后台")));
        slint::platform::update_timers_and_animations();
    })
    .unwrap();
}

/// CS-10：把实际启动检查阻塞在可控屏障上，主窗口仍能处理工具切换。
#[cfg(test)]
#[test]
fn codeagent_startup_check_does_not_block_navigation() {
    super::gui_tests::with_gui(|app| {
        let (started, checking) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        dispatch_center_check(move || {
            started.send(()).unwrap();
            finish.send(wait.recv_timeout(timeout).is_ok()).unwrap();
        });
        checking.recv_timeout(timeout).unwrap();
        app.ui.invoke_select_tool("recursive-extract".into());
        assert_eq!(app.ui.get_active_tool_id(), "recursive-extract");
        assert!(matches!(
            finished.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        assert!(finished.recv_timeout(timeout).unwrap());
    })
    .unwrap();
}
