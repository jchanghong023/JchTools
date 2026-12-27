//! 整应用退出由托盘协调。界面线程只报告进度、请求取消并等待本窗口的安全边界。
use super::{
    cross_clipboard, meeting, AppWindow, ComponentHandle, Rc, RefCell, RuntimeMode, State,
};
use jchtools_foundation::app_exit::{listen, Phase};
use jchtools_ui::{CodeAgentSharing, Meeting};
use slint::{Timer, TimerMode};
use std::{
    cell::{Cell, OnceCell},
    rc::Weak,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::JoinHandle,
    time::Duration,
};

thread_local! {
    static WINDOW: ExitSlot<SlintExit> = const { ExitSlot::new() };
}

type Clipboard = OnceCell<Rc<cross_clipboard::Controller>>;
type Startup = RefCell<Option<JoinHandle<()>>>;

pub(super) struct WindowExit<P = SlintExit> {
    platform: P,
    state: Rc<RefCell<State>>,
    migration_cancel: Arc<AtomicBool>,
    stopping: Cell<bool>,
    closing: Cell<bool>,
}

pub(super) struct SlintExit {
    ui: slint::Weak<AppWindow>,
    clipboard: Rc<Clipboard>,
    meeting: Rc<meeting::Observer>,
    startup: Rc<Startup>,
    drain: Timer,
}

struct ExitSlot<P>(RefCell<Weak<WindowExit<P>>>);

impl<P: ExitPlatform> ExitSlot<P> {
    const fn new() -> Self {
        Self(RefCell::new(Weak::new()))
    }

    fn install(
        &self,
        platform: P,
        state: Rc<RefCell<State>>,
        migration_cancel: Arc<AtomicBool>,
    ) -> Rc<WindowExit<P>> {
        let window = Rc::new(WindowExit {
            platform,
            state,
            migration_cancel,
            stopping: Cell::default(),
            closing: Cell::default(),
        });
        *self.0.borrow_mut() = Rc::downgrade(&window);
        window
    }

    fn stopping(&self) -> bool {
        self.0
            .borrow()
            .upgrade()
            .is_some_and(|window| window.stopping.get())
    }

    fn report(&self, phase: Phase, reply: mpsc::Sender<PhaseReply>) {
        let window = self.0.borrow().upgrade();
        let result = window.map_or_else(
            || Err("主界面已关闭".into()),
            |window| Ok(window.handle_phase(phase)),
        );
        let _ = reply.send(result);
    }
}

pub(super) fn install(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    clipboard: &Rc<Clipboard>,
    meeting: &Rc<meeting::Observer>,
    startup: Rc<Startup>,
    migration_cancel: Arc<AtomicBool>,
) -> Rc<WindowExit> {
    WINDOW.with(|slot| {
        slot.install(
            SlintExit {
                ui: ui.as_weak(),
                clipboard: clipboard.clone(),
                meeting: meeting.clone(),
                startup,
                drain: Timer::default(),
            },
            state.clone(),
            migration_cancel,
        )
    })
}

/// H-09：复用首帧后的后台线程，不在界面线程定位安装目录、查令牌或创建管道。
pub(super) fn start_listener() -> Result<bool, String> {
    attach_listener(
        || jchtools_foundation::app_exit::register(false),
        || {
            listen(|phase| {
                request_window(Duration::from_secs(3), |reply| {
                    slint::invoke_from_event_loop(move || {
                        WINDOW.with(|slot| slot.report(phase, reply));
                    })
                })
            })
        },
    )
}

type PhaseReply = Result<Vec<String>, String>;

fn request_window<E: std::fmt::Display>(
    timeout: Duration,
    post: impl FnOnce(mpsc::Sender<PhaseReply>) -> Result<(), E>,
) -> PhaseReply {
    let (reply, response) = mpsc::channel();
    post(reply).map_err(|e| format!("无法通知主界面：{e}"))?;
    response
        .recv_timeout(timeout)
        .map_err(|e| format!("主界面未响应退出请求：{e}"))?
}

fn attach_listener(
    register: impl FnOnce() -> Result<bool, String>,
    listen: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    if !register()? {
        return Ok(false);
    }
    listen()?;
    Ok(true)
}

pub(super) fn stopping() -> bool {
    WINDOW.with(ExitSlot::stopping)
}

pub(super) fn foreground_stopping() -> bool {
    WINDOW.with(|slot| {
        let window = slot.0.borrow().upgrade();
        window.is_some_and(|window| window.stopping.get() || window.closing.get())
    })
}

pub(super) fn window_labels(ui: &AppWindow) -> Option<Vec<&'static str>> {
    WINDOW.with(|slot| {
        slot.0
            .borrow()
            .upgrade()
            .map(|window| window.window_labels(ui))
    })
}

pub(super) fn has_window_coordinator() -> bool {
    WINDOW.with(|slot| slot.0.borrow().upgrade().is_some())
}

pub(super) fn start_window_close(ui: &AppWindow) -> bool {
    WINDOW.with(|slot| {
        let window = slot.0.borrow().upgrade();
        if let Some(window) = window {
            window.start_window_close(ui);
            true
        } else {
            false
        }
    })
}

/// The X button cancels only work owned by this window; the controller does not stop the
/// host-side appointment or clipboard receivers.
pub(super) fn cancel_foreground_callbacks() {
    WINDOW.with(|slot| {
        if let Some(window) = slot.0.borrow().upgrade() {
            window.stop_foreground_callbacks();
        }
    });
}

pub(super) trait ExitPlatform: 'static {
    type QuitError: std::fmt::Display;

    fn view(&self) -> Option<AppWindow>;
    fn background_activity(&self) -> BackgroundActivity;
    fn stop_meeting(&self);
    fn stop_clipboard(&self);
    fn polling(&self) -> bool;
    fn start_polling(&self, tick: impl Fn() + 'static);
    fn stop_polling(&self);
    fn quit(&self) -> Result<(), Self::QuitError>;
}

#[derive(Clone, Copy, Default)]
pub(super) struct BackgroundActivity {
    meeting: bool,
    clipboard: bool,
    migration: bool,
}

#[derive(Clone, Copy, Default)]
struct Activities {
    runtime: RuntimeMode,
    engine_busy: bool,
    engine_controlled: bool,
    convert_preparing: bool,
    convert_initializing: bool,
    convert_runtime_saving: bool,
    snap_initializing: bool,
    snap_copy_saving: bool,
    pending_selection: usize,
    plan_recompute_inflight: usize,
    meeting_active: bool,
    meeting_pending: bool,
    meeting_saving: bool,
    clipboard_active: bool,
    trial_active: bool,
    sharing_busy: bool,
    accounts_busy: bool,
    center_test_busy: bool,
    local_test_busy: bool,
    codeagent_pending: bool,
    scheduled_pending: bool,
    exceed_busy: bool,
    system_pressure_pending: bool,
    update_check_pending: bool,
    update_install_pending: bool,
    migration: bool,
    welink_pending: bool,
    red_clipboard_pending: bool,
    accounts_saving: bool,
    proxy_testing: bool,
    proxy_writing: bool,
    visual_transfer_active: bool,
}

impl Activities {
    fn capture(ui: &AppWindow, state: &State, background: BackgroundActivity) -> Self {
        let meeting = ui.global::<Meeting<'_>>();
        let sharing = ui.global::<CodeAgentSharing<'_>>();
        Self {
            runtime: state.runtime,
            engine_busy: ui.get_busy(),
            engine_controlled: state.control.is_some(),
            convert_preparing: ui.get_convert_preparing(),
            convert_initializing: ui.get_convert_initializing(),
            convert_runtime_saving: ui.get_convert_runtime_saving(),
            snap_initializing: ui.get_snap_initializing(),
            snap_copy_saving: ui.get_snap_copy_saving(),
            pending_selection: state.pending_selection,
            plan_recompute_inflight: state.plan_recompute_inflight,
            meeting_active: background.meeting,
            meeting_pending: meeting.get_pending(),
            meeting_saving: meeting.get_saving(),
            clipboard_active: background.clipboard,
            trial_active: sharing.get_trial_active(),
            sharing_busy: sharing.get_busy(),
            accounts_busy: sharing.get_accounts_busy(),
            center_test_busy: sharing.get_center_test_busy(),
            local_test_busy: sharing.get_local_test_busy(),
            codeagent_pending: ui.get_codeagent_pending(),
            scheduled_pending: ui.get_scheduled_pending(),
            exceed_busy: ui.get_exceed_busy(),
            system_pressure_pending: ui.get_system_pressure_pending(),
            update_check_pending: ui.get_update_check_pending(),
            update_install_pending: ui.get_update_install_pending(),
            migration: background.migration,
            welink_pending: !ui.get_welink_operation().is_empty(),
            red_clipboard_pending: !ui.get_red_clipboard_operation().is_empty(),
            accounts_saving: sharing.get_accounts_saving(),
            proxy_testing: ui.get_proxy_testing(),
            proxy_writing: ui.get_proxy_writing(),
            visual_transfer_active: ui.get_visual_transfer_active(),
        }
    }

    fn for_window(mut self) -> Self {
        // 未确认的只读页面查询及启动迁移不是用户要求等待的前台操作。
        self.accounts_busy = false;
        self.migration = false;
        self
    }

    fn labels(self) -> impl Iterator<Item = &'static str> {
        [
            (self.engine_busy || self.engine_controlled).then(|| match self.runtime {
                RuntimeMode::Organizer => "目录整理",
                RuntimeMode::Extract => "递归解压",
                RuntimeMode::Md => "MD 整理",
                RuntimeMode::Git => "Git 文件任务",
                RuntimeMode::MarkdownConverter => "文件转 Markdown",
            }),
            self.convert_preparing.then_some("文件转 Markdown 启动检查"),
            (self.convert_initializing || self.convert_runtime_saving)
                .then_some("可选组件或运行设置"),
            self.snap_initializing.then_some("截图组件初始化"),
            self.snap_copy_saving.then_some("保存图片复制设置"),
            (self.pending_selection != 0 || self.plan_recompute_inflight != 0)
                .then_some("保存目录整理计划"),
            (self.meeting_active || self.meeting_pending || self.meeting_saving)
                .then_some("会议预约前台操作"),
            self.clipboard_active.then_some("跨机剪贴板"),
            self.trial_active.then_some("模型试用"),
            (self.sharing_busy
                || self.accounts_busy
                || self.accounts_saving
                || self.center_test_busy
                || self.local_test_busy)
                .then_some("模型共享配置或连接测试"),
            self.codeagent_pending.then_some("CodeAgent 操作"),
            (self.scheduled_pending || self.exceed_busy).then_some("定时任务管理"),
            self.system_pressure_pending.then_some("系统压力记录操作"),
            (self.update_check_pending || self.update_install_pending).then_some("应用更新操作"),
            self.migration.then_some("运行目录启动迁移"),
            self.welink_pending.then_some("WeLink 黄区转发操作"),
            self.red_clipboard_pending.then_some("红区粘贴板操作"),
            self.proxy_testing.then_some("代理延迟测试"),
            self.proxy_writing.then_some("保存代理设置"),
            self.visual_transfer_active.then_some("视觉传输"),
        ]
        .into_iter()
        .flatten()
    }
}

fn respond_to_phase(
    phase: Phase,
    stopping: &Cell<bool>,
    activities: impl FnOnce() -> Activities,
    begin_stop: impl FnOnce(),
    ensure_drain: impl FnOnce(),
) -> Vec<String> {
    match phase {
        Phase::Prepare => activities().labels().map(str::to_owned).collect(),
        // 请求期间只暂停接单；取消后无需重建任何任务或窗口。
        Phase::Cancel => Vec::new(),
        Phase::Stop => {
            if !stopping.replace(true) {
                begin_stop();
            }
            ensure_drain();
            Vec::new()
        }
    }
}

fn finish_when_idle<E: std::fmt::Display>(
    activities: Activities,
    stop_polling: impl FnOnce(),
    quit: impl FnOnce() -> Result<(), E>,
) {
    if activities.labels().next().is_some() {
        return;
    }
    stop_polling();
    if let Err(error) = quit() {
        tracing::warn!(%error, "无法退出主界面事件循环");
    }
}

impl<P: ExitPlatform> WindowExit<P> {
    fn activities(&self, ui: &AppWindow) -> Activities {
        Activities::capture(ui, &self.state.borrow(), self.platform.background_activity())
    }

    fn handle_phase(self: &Rc<Self>, phase: Phase) -> Vec<String> {
        let Some(ui) = self.platform.view() else {
            return Vec::new();
        };
        respond_to_phase(
            phase,
            &self.stopping,
            || self.activities(&ui),
            || self.begin_stop(&ui),
            || self.ensure_drain(),
        )
    }

    fn ensure_drain(self: &Rc<Self>) {
        if !self.platform.polling() {
            let target = Rc::downgrade(self);
            self.platform.start_polling(move || {
                if let Some(window) = target.upgrade() {
                    window.finish_if_idle();
                }
            });
        }
    }

    fn window_labels(&self, ui: &AppWindow) -> Vec<&'static str> {
        self.activities(ui).for_window().labels().collect()
    }

    fn start_window_close(self: &Rc<Self>, ui: &AppWindow) {
        self.closing.set(true);
        self.state.borrow_mut().close_after = true;
        ui.set_close_draining(true);
        self.stop_window_operations(ui);
        self.ensure_drain();
    }

    fn finish_if_idle(&self) {
        let Some(ui) = self.platform.view() else { return };
        // 转换结果未确认时，普通关窗撤回，让用户能查看最后的文件和提示。
        if self.closing.get() && !self.stopping.get() && !self.state.borrow().close_after {
            self.closing.set(false);
            ui.set_close_draining(false);
            self.platform.stop_polling();
            return;
        }
        let activities = self.activities(&ui);
        finish_when_idle(
            if self.stopping.get() {
                activities
            } else {
                activities.for_window()
            },
            || self.platform.stop_polling(),
            || self.platform.quit(),
        );
    }

    fn begin_stop(&self, ui: &AppWindow) {
        self.state.borrow_mut().close_after = false;
        self.migration_cancel.store(true, Ordering::Release);
        self.stop_window_operations(ui);
        ui.set_close_confirming(false);
        ui.set_close_draining(true);
        ui.set_status("正在停止任务，完成当前安全操作后退出".into());
    }

    fn stop_window_operations(&self, ui: &AppWindow) {
        {
            let mut state = self.state.borrow_mut();
            super::wiring::cancel_extract_count(&mut state);
            state.cancel_all_running();
            state.codeagent_sharing.stop_trial();
        }
        super::md_git::decline_md_override(ui, &self.state);
        self.stop_foreground_callbacks();
        super::proxy_management::stop_for_exit(ui);
        if ui.get_visual_transfer_active() {
            ui.invoke_visual_transfer_stop();
        }
        ui.set_confirm_kind(0);
    }

    fn stop_foreground_callbacks(&self) {
        self.platform.stop_meeting();
        self.platform.stop_clipboard();
    }
}

impl ExitPlatform for SlintExit {
    type QuitError = slint::EventLoopError;

    fn view(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    fn background_activity(&self) -> BackgroundActivity {
        BackgroundActivity {
            meeting: self.meeting.active(),
            clipboard: self.clipboard.get().is_some_and(|clip| clip.active()),
            migration: self
                .startup
                .borrow()
                .as_ref()
                .is_some_and(|worker| !worker.is_finished()),
        }
    }

    fn stop_meeting(&self) {
        self.meeting.stop_for_exit();
    }

    fn stop_clipboard(&self) {
        if let Some(clipboard) = self.clipboard.get() {
            clipboard.stop_for_exit();
        }
    }

    fn polling(&self) -> bool {
        self.drain.running()
    }

    fn start_polling(&self, tick: impl Fn() + 'static) {
        self.drain
            .start(TimerMode::Repeated, Duration::from_millis(50), tick);
    }

    fn stop_polling(&self) {
        self.drain.stop();
    }

    fn quit(&self) -> Result<(), Self::QuitError> {
        slint::quit_event_loop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::model_fixture::model;

    struct ExitHarness {
        ui: slint::Weak<AppWindow>,
        background: Cell<BackgroundActivity>,
        meeting_stop_requests: Cell<usize>,
        clipboard_stop_requests: Cell<usize>,
        poll: RefCell<Option<Rc<dyn Fn()>>>,
        quits: Cell<usize>,
    }

    impl ExitHarness {
        fn new(ui: &AppWindow) -> Rc<Self> {
            Rc::new(Self {
                ui: ui.as_weak(),
                background: Cell::default(),
                meeting_stop_requests: Cell::default(),
                clipboard_stop_requests: Cell::default(),
                poll: RefCell::default(),
                quits: Cell::default(),
            })
        }
    }

    impl ExitPlatform for Rc<ExitHarness> {
        type QuitError = std::convert::Infallible;

        fn view(&self) -> Option<AppWindow> {
            self.ui.upgrade()
        }

        fn background_activity(&self) -> BackgroundActivity {
            self.background.get()
        }

        fn stop_meeting(&self) {
            self.meeting_stop_requests
                .set(self.meeting_stop_requests.get() + 1);
        }

        fn stop_clipboard(&self) {
            self.clipboard_stop_requests
                .set(self.clipboard_stop_requests.get() + 1);
        }

        fn polling(&self) -> bool {
            self.poll.borrow().is_some()
        }

        fn start_polling(&self, tick: impl Fn() + 'static) {
            *self.poll.borrow_mut() = Some(Rc::new(tick));
        }

        fn stop_polling(&self) {
            self.poll.borrow_mut().take();
        }

        fn quit(&self) -> Result<(), Self::QuitError> {
            self.quits.set(self.quits.get() + 1);
            Ok(())
        }
    }

    fn send_phase<P: ExitPlatform>(slot: &ExitSlot<P>, phase: Phase) -> PhaseReply {
        request_window(Duration::ZERO, |reply| {
            slot.report(phase, reply);
            Ok::<_, std::convert::Infallible>(())
        })
    }

    #[test]
    fn tray_exit_rechecks_live_activity_until_every_shutdown_barrier_clears() {
        let ui = model();
        let effects = ExitHarness::new(&ui);
        let slot = ExitSlot::new();
        let mut state = super::super::run::initial_state();
        let engine = Arc::new(super::super::Control::default());
        let conversion = Arc::new(AtomicBool::new(false));
        state.runtime = RuntimeMode::Extract;
        state.control = Some(engine.clone());
        state.convert_cancel = Some(conversion.clone());
        state.pending_selection = 1;
        state.close_after = true;
        let state = Rc::new(RefCell::new(state));
        let migration_cancel = Arc::new(AtomicBool::new(false));
        let coordinator = slot.install(effects.clone(), state.clone(), migration_cancel.clone());
        ui.set_update_check_pending(true);
        effects.background.set(BackgroundActivity {
            meeting: true,
            clipboard: true,
            migration: true,
        });

        assert_eq!(
            send_phase(&slot, Phase::Prepare).unwrap(),
            [
                "递归解压",
                "保存目录整理计划",
                "会议预约前台操作",
                "跨机剪贴板",
                "应用更新操作",
                "运行目录启动迁移",
            ]
        );
        assert!(send_phase(&slot, Phase::Cancel).unwrap().is_empty());
        assert!(!slot.stopping());
        assert!(!engine.is_cancelled());
        assert!(!conversion.load(Ordering::Acquire));
        assert!(!migration_cancel.load(Ordering::Acquire));

        assert!(send_phase(&slot, Phase::Stop).unwrap().is_empty());
        assert!(slot.stopping());
        assert!(engine.is_cancelled() && conversion.load(Ordering::Acquire));
        assert!(migration_cancel.load(Ordering::Acquire));
        assert!(!state.borrow().close_after);
        assert!(send_phase(&slot, Phase::Stop).unwrap().is_empty());
        assert_eq!(effects.meeting_stop_requests.get(), 1);
        assert_eq!(effects.clipboard_stop_requests.get(), 1);

        let poll = effects.poll.borrow().as_ref().unwrap().clone();
        poll();
        assert_eq!(effects.quits.get(), 0);

        // 独立操作分批结束。普通任务的取消不是收尾完成，也不能代替其它操作完成。
        {
            let mut state = state.borrow_mut();
            state.control = None;
            state.pending_selection = 0;
            state.plan_recompute_inflight = 1;
        }
        effects.background.set(BackgroundActivity {
            clipboard: true,
            ..BackgroundActivity::default()
        });
        assert_eq!(
            send_phase(&slot, Phase::Prepare).unwrap(),
            ["保存目录整理计划", "跨机剪贴板", "应用更新操作"]
        );

        state.borrow_mut().plan_recompute_inflight = 0;
        ui.set_update_check_pending(false);
        poll();
        assert_eq!(effects.quits.get(), 0, "剪贴板仍在收尾");

        effects.background.set(BackgroundActivity::default());
        poll();
        assert_eq!(effects.quits.get(), 1);
        assert!(!effects.polling());

        drop(coordinator);
        assert_eq!(
            send_phase(&slot, Phase::Prepare).unwrap_err(),
            "主界面已关闭"
        );
        assert!(!slot.stopping());
        poll();
        assert_eq!(effects.quits.get(), 1, "已销毁窗口的过期回调不得退出循环");
    }

    #[test]
    fn tray_stop_waits_for_model_trial_to_report_its_terminal() {
        let ui = model();
        let effects = ExitHarness::new(&ui);
        let slot = ExitSlot::new();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        state.borrow_mut().codeagent_sharing.install_test_trial();
        let coordinator = slot.install(
            effects.clone(),
            state,
            Arc::new(AtomicBool::new(false)),
        );
        let sharing = ui.global::<CodeAgentSharing<'_>>();
        sharing.set_trial_active(true);
        sharing.set_trial_stopping(true);
        assert_eq!(send_phase(&slot, Phase::Prepare).unwrap(), ["模型试用"]);
        assert!(send_phase(&slot, Phase::Cancel).unwrap().is_empty());
        assert!(send_phase(&slot, Phase::Stop).unwrap().is_empty());
        assert!(sharing.get_trial_active());
        let poll = effects.poll.borrow().as_ref().unwrap().clone();
        poll();
        assert_eq!(effects.quits.get(), 0);
        sharing.set_trial_active(false);
        sharing.set_trial_stopping(false);
        poll();
        assert_eq!(effects.quits.get(), 1);
        drop(coordinator);
    }

    #[test]
    fn installed_exit_preserves_the_confirmation_until_tray_commits_stop() {
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let migration_cancel = Arc::new(AtomicBool::new(false));
        let coordinator = install(
            &ui,
            &state,
            &Rc::new(Clipboard::new()),
            &meeting::wire(&ui),
            Rc::new(Startup::default()),
            migration_cancel.clone(),
        );
        let send = |phase| WINDOW.with(|slot| send_phase(slot, phase)).unwrap();

        ui.set_busy(true);
        for (mode, label) in [
            (RuntimeMode::Organizer, "目录整理"),
            (RuntimeMode::Md, "MD 整理"),
            (RuntimeMode::Git, "Git 文件任务"),
            (RuntimeMode::MarkdownConverter, "文件转 Markdown"),
        ] {
            state.borrow_mut().runtime = mode;
            assert_eq!(send(Phase::Prepare), [label]);
        }

        ui.set_confirm_kind(4);
        ui.set_status("等待确认原操作".into());
        assert!(send(Phase::Cancel).is_empty());
        assert!(!stopping());
        assert_eq!(ui.get_confirm_kind(), 4);
        assert_eq!(ui.get_status().as_str(), "等待确认原操作");
        assert!(!migration_cancel.load(Ordering::Acquire));

        // 停止登记的轮询随协调器释放；测试不运行事件循环。
        assert!(send(Phase::Stop).is_empty());
        assert!(stopping());
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(ui.get_status().as_str().contains("安全操作后退出"));
        assert!(migration_cancel.load(Ordering::Acquire));
        drop(coordinator);
        assert!(!stopping());
    }

    #[test]
    fn normal_close_waits_for_proxy_and_installer_and_blocks_fresh_work() {
        let ui = model();
        let effects = ExitHarness::new(&ui);
        let slot = ExitSlot::new();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let coordinator = slot.install(effects.clone(), state.clone(), Arc::default());

        ui.set_proxy_testing(true);
        ui.set_update_install_pending(true);
        assert_eq!(
            coordinator.window_labels(&ui),
            ["应用更新操作", "代理延迟测试"]
        );
        coordinator.start_window_close(&ui);
        assert!(state.borrow().close_after);
        assert!(ui.get_close_draining());
        let poll = effects.poll.borrow().as_ref().unwrap().clone();

        ui.set_proxy_testing(false);
        poll();
        assert_eq!(effects.quits.get(), 0);
        ui.set_update_install_pending(false);
        poll();
        assert_eq!(effects.quits.get(), 1);
    }

    #[test]
    fn tray_lists_visual_reception_and_waits_for_its_terminal() {
        let ui = model();
        let effects = ExitHarness::new(&ui);
        let slot = ExitSlot::new();
        let coordinator = slot.install(
            effects.clone(),
            Rc::new(RefCell::new(super::super::run::initial_state())),
            Arc::default(),
        );
        ui.set_visual_transfer_active(true);
        assert_eq!(send_phase(&slot, Phase::Prepare).unwrap(), ["视觉传输"]);
        send_phase(&slot, Phase::Stop).unwrap();
        let poll = effects.poll.borrow().as_ref().unwrap().clone();
        assert_eq!(effects.quits.get(), 0);
        poll();
        assert_eq!(effects.quits.get(), 0);
        ui.set_visual_transfer_active(false);
        poll();
        assert_eq!(effects.quits.get(), 1);
        drop(coordinator);
    }

    #[test]
    fn cancelled_request_does_not_stop_work_and_stop_is_idempotent() {
        let stopping = Cell::new(false);
        respond_to_phase(
            Phase::Cancel,
            &stopping,
            || panic!("无需检查任务"),
            || panic!("取消退出后仍可工作"),
            || panic!("取消退出后不能关窗"),
        );
        assert!(!stopping.get());

        let cancelled = Cell::new(false);
        for _ in 0..2 {
            respond_to_phase(
                Phase::Stop,
                &stopping,
                || panic!("收到停止请求时不需要上报清单"),
                || assert!(!cancelled.replace(true), "重复停止不得重复取消工作"),
                || assert!(cancelled.get(), "等待收尾前必须取消工作"),
            );
        }
        assert!(stopping.get() && cancelled.get());
    }

    #[test]
    fn shutdown_waits_for_independent_background_work_to_finish() {
        let polling = Cell::new(true);
        finish_when_idle(
            Activities {
                migration: true,
                clipboard_active: true,
                ..Activities::default()
            },
            || panic!("仍有任务时不能停止查询"),
            || -> Result<(), &str> { panic!("仍有任务时不能退出") },
        );
        finish_when_idle(
            Activities::default(),
            || polling.set(false),
            || {
                assert!(!polling.get());
                Err("事件循环错误")
            },
        );
        assert!(!polling.get());
    }

    #[test]
    fn each_live_operation_blocks_quit_until_its_property_clears() {
        type SetActivity = fn(&AppWindow, bool);
        let activities: [(SetActivity, &str); 18] = [
            (AppWindow::set_busy, "目录整理"),
            (AppWindow::set_convert_preparing, "文件转 Markdown 启动检查"),
            (AppWindow::set_convert_initializing, "可选组件或运行设置"),
            (AppWindow::set_convert_runtime_saving, "可选组件或运行设置"),
            (AppWindow::set_snap_initializing, "截图组件初始化"),
            (AppWindow::set_snap_copy_saving, "保存图片复制设置"),
            (
                |ui, on| ui.global::<Meeting<'_>>().set_pending(on),
                "会议预约前台操作",
            ),
            (
                |ui, on| ui.global::<Meeting<'_>>().set_saving(on),
                "会议预约前台操作",
            ),
            (
                |ui, on| ui.global::<CodeAgentSharing<'_>>().set_trial_active(on),
                "模型试用",
            ),
            (
                |ui, on| ui.global::<CodeAgentSharing<'_>>().set_busy(on),
                "模型共享配置或连接测试",
            ),
            (
                |ui, on| ui.global::<CodeAgentSharing<'_>>().set_accounts_busy(on),
                "模型共享配置或连接测试",
            ),
            (
                |ui, on| ui.global::<CodeAgentSharing<'_>>().set_center_test_busy(on),
                "模型共享配置或连接测试",
            ),
            (
                |ui, on| ui.global::<CodeAgentSharing<'_>>().set_local_test_busy(on),
                "模型共享配置或连接测试",
            ),
            (AppWindow::set_codeagent_pending, "CodeAgent 操作"),
            (AppWindow::set_scheduled_pending, "定时任务管理"),
            (AppWindow::set_exceed_busy, "定时任务管理"),
            (AppWindow::set_system_pressure_pending, "系统压力记录操作"),
            (AppWindow::set_update_check_pending, "应用更新操作"),
        ];
        let ui = model();
        for (set, label) in activities {
            let effects = ExitHarness::new(&ui);
            let slot = ExitSlot::new();
            let _coordinator = slot.install(
                effects.clone(),
                Rc::new(RefCell::new(super::super::run::initial_state())),
                Arc::default(),
            );

            set(&ui, true);
            assert_eq!(send_phase(&slot, Phase::Prepare).unwrap(), [label]);
            send_phase(&slot, Phase::Stop).unwrap();
            let poll = effects.poll.borrow().as_ref().unwrap().clone();
            poll();
            assert_eq!(effects.quits.get(), 0, "{label}尚未完成");

            set(&ui, false);
            poll();
            assert_eq!(effects.quits.get(), 1, "{label}完成后应允许退出");
        }
    }

    #[test]
    fn failed_or_unanswered_exit_notifications_are_not_safe_to_exit() {
        assert_eq!(
            request_window(Duration::ZERO, |_| Err("循环已停止")).unwrap_err(),
            "无法通知主界面：循环已停止"
        );
        assert!(request_window(Duration::ZERO, |_| Ok::<(), &str>(()))
            .unwrap_err()
            .starts_with("主界面未响应退出请求"));
        let mut queued = None;
        assert!(request_window(Duration::ZERO, |reply| {
            queued = Some(reply);
            Ok::<(), &str>(())
        })
        .unwrap_err()
        .starts_with("主界面未响应退出请求"));
        drop(queued);
    }

    #[test]
    fn exit_listener_refuses_registration_during_shutdown_and_keeps_errors() {
        assert_eq!(
            attach_listener(|| Ok(false), || panic!("正在退出，不接新任务")),
            Ok(false)
        );
        assert_eq!(
            attach_listener(|| Err("注册失败".into()), || panic!("尚未注册")),
            Err("注册失败".into())
        );
        assert_eq!(
            attach_listener(|| Ok(true), || Err("通道失败".into())),
            Err("通道失败".into())
        );
        assert_eq!(attach_listener(|| Ok(true), || Ok(())), Ok(true));
    }
}
