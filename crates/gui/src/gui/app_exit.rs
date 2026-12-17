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
    static WINDOW: RefCell<Weak<WindowExit>> = const { RefCell::new(Weak::new()) };
}

type Clipboard = OnceCell<Rc<cross_clipboard::Controller>>;
type Startup = RefCell<Option<JoinHandle<()>>>;

pub(super) struct WindowExit {
    ui: slint::Weak<AppWindow>,
    state: Rc<RefCell<State>>,
    clipboard: Rc<Clipboard>,
    meeting: Rc<meeting::Observer>,
    startup: Rc<Startup>,
    migration_cancel: Arc<AtomicBool>,
    stopping: Cell<bool>,
    drain: Timer,
}

pub(super) fn install(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    clipboard: &Rc<Clipboard>,
    meeting: &Rc<meeting::Observer>,
    startup: Rc<Startup>,
    migration_cancel: Arc<AtomicBool>,
) -> Rc<WindowExit> {
    let window = Rc::new(WindowExit {
        ui: ui.as_weak(),
        state: state.clone(),
        clipboard: clipboard.clone(),
        meeting: meeting.clone(),
        startup,
        migration_cancel,
        stopping: Cell::default(),
        drain: Timer::default(),
    });
    WINDOW.with(|slot| *slot.borrow_mut() = Rc::downgrade(&window));
    window
}

/// H-09：复用首帧后的后台线程，不在界面线程定位安装目录、查令牌或创建管道。
pub(super) fn start_listener() -> Result<bool, String> {
    if !jchtools_foundation::app_exit::register(false)? {
        return Ok(false);
    }
    listen(|phase| {
        let (reply, response) = mpsc::channel();
        slint::invoke_from_event_loop(move || {
            let window = WINDOW.with(|slot| slot.borrow().upgrade());
            let result = window.map_or_else(
                || Err("主界面已关闭".into()),
                |window| Ok(window.handle_phase(phase)),
            );
            let _ = reply.send(result);
        })
        .map_err(|e| format!("无法通知主界面：{e}"))?;
        response
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| format!("主界面未响应退出请求：{e}"))?
    })?;
    Ok(true)
}

pub(super) fn stopping() -> bool {
    WINDOW.with(|slot| {
        slot.borrow()
            .upgrade()
            .is_some_and(|window| window.stopping.get())
    })
}

impl WindowExit {
    fn activities(&self, ui: &AppWindow) -> impl Iterator<Item = &'static str> {
        let state = self.state.borrow();
        let meeting = ui.global::<Meeting<'_>>();
        let sharing = ui.global::<CodeAgentSharing<'_>>();
        let engine_label = match state.runtime {
            RuntimeMode::Organizer => "目录整理",
            RuntimeMode::Extract => "递归解压",
            RuntimeMode::Md => "MD 整理",
            RuntimeMode::Git => "Git 文件任务",
            RuntimeMode::MarkdownConverter => "文件转 Markdown",
        };
        [
            (ui.get_busy() || state.control.is_some()).then_some(engine_label),
            ui.get_convert_preparing()
                .then_some("文件转 Markdown 启动检查"),
            (ui.get_convert_initializing() || ui.get_convert_runtime_saving())
                .then_some("可选组件或运行设置"),
            ui.get_snap_initializing().then_some("截图组件初始化"),
            ui.get_snap_copy_saving().then_some("保存图片复制设置"),
            (state.pending_selection != 0 || state.plan_recompute_inflight != 0)
                .then_some("保存目录整理计划"),
            (self.meeting.active() || meeting.get_pending() || meeting.get_saving())
                .then_some("会议预约前台操作"),
            self.clipboard
                .get()
                .is_some_and(|clip| clip.active())
                .then_some("跨机剪贴板"),
            sharing.get_trial_active().then_some("模型试用"),
            (sharing.get_busy()
                || sharing.get_accounts_busy()
                || sharing.get_center_test_busy()
                || sharing.get_local_test_busy())
            .then_some("模型共享配置或连接测试"),
            ui.get_codeagent_pending().then_some("CodeAgent 操作"),
            (ui.get_scheduled_pending() || ui.get_exceed_busy()).then_some("定时任务管理"),
            ui.get_system_pressure_pending()
                .then_some("系统压力记录操作"),
            (ui.get_update_handoff() || ui.get_update_check_pending()).then_some("应用更新操作"),
            self.startup
                .borrow()
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
                .then_some("运行目录启动迁移"),
        ]
        .into_iter()
        .flatten()
    }

    fn handle_phase(self: &Rc<Self>, phase: Phase) -> Vec<String> {
        let Some(ui) = self.ui.upgrade() else {
            return Vec::new();
        };
        match phase {
            Phase::Prepare => self.activities(&ui).map(str::to_owned).collect(),
            Phase::Cancel => Vec::new(), // 请求期间只暂停接单；取消后无需重建任何任务或窗口。
            Phase::Stop => {
                if !self.stopping.replace(true) {
                    self.begin_stop(&ui);
                }
                if !self.drain.running() {
                    let target = Rc::downgrade(self);
                    self.drain
                        .start(TimerMode::Repeated, Duration::from_millis(50), move || {
                            if let Some(window) = target.upgrade() {
                                window.finish_if_idle();
                            }
                        });
                }
                Vec::new()
            }
        }
    }

    fn finish_if_idle(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.activities(&ui).next().is_some() {
            return;
        }
        self.drain.stop();
        cross_clipboard::Controller::remove_tray(&ui);
        if let Err(error) = slint::quit_event_loop() {
            tracing::warn!(%error, "无法退出主界面事件循环");
        }
    }

    fn begin_stop(&self, ui: &AppWindow) {
        // 不设置 close_after：普通关窗的终态可能在剪贴板等独立任务收尾前退出循环。
        let mut state = self.state.borrow_mut();
        state.close_after = false;
        state.cancel_all_running();
        state.codeagent_sharing.stop_trial();
        drop(state);
        self.migration_cancel.store(true, Ordering::Release);
        self.meeting.stop_for_exit();
        if let Some(clipboard) = self.clipboard.get() {
            clipboard.stop_for_exit();
        }
        ui.set_confirm_kind(0);
        ui.set_status("正在停止任务，完成当前安全操作后退出".into());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::gui::{gui_tests::with_gui, task_flow::begin_task_run};

    #[test]
    fn prepare_and_cancel_leave_the_task_and_window_confirmation_alone() {
        with_gui(|app| {
            let owned_task = begin_task_run(&app.ui, &app.state, RuntimeMode::Git);
            app.ui.set_confirm_kind(2);
            let window = Rc::new(WindowExit {
                ui: app.ui.as_weak(),
                state: app.state.clone(),
                clipboard: Rc::default(),
                meeting: Rc::default(),
                startup: Rc::default(),
                migration_cancel: Arc::default(),
                stopping: Cell::default(),
                drain: Timer::default(),
            });
            assert!(window
                .handle_phase(Phase::Prepare)
                .iter()
                .any(|task| task == "Git 文件任务"));
            assert!(window.handle_phase(Phase::Cancel).is_empty());
            assert!(!owned_task.is_cancelled());
            assert!(app.ui.get_busy());
            assert_eq!(app.ui.get_confirm_kind(), 2);

            assert!(window.handle_phase(Phase::Stop).is_empty());
            assert!(owned_task.is_cancelled());
            assert_eq!(app.ui.get_confirm_kind(), 0);
            assert!(window.activities(&app.ui).next().is_some());
        })
        .unwrap();
    }
}
