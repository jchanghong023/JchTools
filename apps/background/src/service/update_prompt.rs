//! P-17：后台独立更新提示窗口与立即安装、稍后再说动作。
//!
//! 调度线程只投递已释放更新锁的版本；窗口投递、去重、显示确认和安装动作均在
//! 现有 Slint 事件循环上完成。安装直接调用应用更新入口，不转发前台窗口。

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Instant;

use jchtools_assets::app_update;
use jchtools_foundation::logging;
use slint::{winit_030::winit::window::WindowAttributes, ComponentHandle};

use super::update::{Check, InstallPermit};

use crate::result_window::{
    apply_update_prompt_theme, hide_update_prompt, show_update_prompt, update_prompt_visible,
    UpdatePromptWindow,
};

/// 在现有事件循环与系统主题下显示更新提示；同版本成功显示一次后不再重复。
pub(super) fn show(check: &Arc<Check>, version: String) {
    show_with(Arc::new(NativeRuntime(Arc::clone(check))), version);
}

type PromptReady = Box<dyn FnOnce(Result<bool, String>) + Send>;

thread_local! {
    static CREATING_PROMPT: Cell<bool> = const { Cell::new(false) };
}

// 在首次创建原生窗口时就禁止激活；之后仅提升窗口层级，不夺走键盘焦点。
pub(super) fn window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    if CREATING_PROMPT.get() {
        attrs.with_active(false)
    } else {
        attrs
    }
}

trait PromptRuntime: Send + Sync {
    fn prompt_shown(&self, version: &str) -> Result<bool, String>;
    fn mark_prompt_shown(&self, version: &str) -> Result<(), String>;
    fn begin_install(&self) -> Result<Option<InstallPermit>, String>;
    fn install_detached(&self, version: &str, permit: Option<InstallPermit>) -> Result<(), String>;
    fn create(&self) -> Result<UpdatePromptWindow, String>;
    fn theme(&self, window: &UpdatePromptWindow);
    fn present(&self, window: &UpdatePromptWindow, ready: PromptReady) -> Result<(), String>;
    fn hide(&self, window: &UpdatePromptWindow);
    fn visible(&self, window: &UpdatePromptWindow) -> bool;
    fn dispatch(&self, job: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String>;
    fn spawn(&self, name: &str, job: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String>;
}

struct NativeRuntime(Arc<Check>);

impl PromptRuntime for NativeRuntime {
    fn prompt_shown(&self, version: &str) -> Result<bool, String> {
        app_update::prompt_shown(version)
    }

    fn mark_prompt_shown(&self, version: &str) -> Result<(), String> {
        app_update::mark_prompt_shown(version)
    }

    fn begin_install(&self) -> Result<Option<InstallPermit>, String> {
        self.0.begin_install().map(Some)
    }

    fn install_detached(&self, version: &str, permit: Option<InstallPermit>) -> Result<(), String> {
        app_update::install_detached(version, || drop(permit))
    }

    fn create(&self) -> Result<UpdatePromptWindow, String> {
        CREATING_PROMPT.set(true);
        let result = UpdatePromptWindow::new().map_err(|error| error.to_string());
        CREATING_PROMPT.set(false);
        result
    }

    fn theme(&self, window: &UpdatePromptWindow) {
        apply_update_prompt_theme(window);
    }

    fn present(&self, window: &UpdatePromptWindow, ready: PromptReady) -> Result<(), String> {
        show_update_prompt(window, ready)
    }

    fn hide(&self, window: &UpdatePromptWindow) {
        hide_update_prompt(window);
    }

    fn visible(&self, window: &UpdatePromptWindow) -> bool {
        update_prompt_visible(window)
    }

    fn dispatch(&self, job: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String> {
        slint::invoke_from_event_loop(job).map_err(|error| error.to_string())
    }

    fn spawn(&self, name: &str, job: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String> {
        let span = tracing::Span::current();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _entered = span.enter();
                job();
            })
            .map(drop)
            .map_err(|error| error.to_string())
    }
}

struct PromptSlot {
    generation: u64,
    version: String,
    window: UpdatePromptWindow,
    installing: bool,
}

#[derive(Default)]
struct PromptUi {
    slot: Option<PromptSlot>,
    generation: u64,
}

thread_local! {
    static UI: RefCell<PromptUi> = RefCell::new(PromptUi::default());
}

#[derive(Clone, Copy)]
enum InstallClick {
    Current,
    Duplicate,
    Stale,
}

fn show_with(runtime: Arc<dyn PromptRuntime>, version: String) {
    let operation_id = logging::new_operation_id();
    let started = Instant::now();
    tracing::info!(
        component = "update_prompt",
        event = "update_prompt_requested",
        version = version.as_str(),
        operation_id = operation_id.as_str(),
        "后台请求显示更新提示"
    );
    match runtime.prompt_shown(&version) {
        Ok(true) => {
            tracing::debug!(
                component = "update_prompt",
                event = "update_prompt_skipped",
                stage = "already_shown",
                version = version.as_str(),
                operation_id = operation_id.as_str(),
                elapsed_ms = logging::elapsed_ms(started),
                "同版本更新提示已成功显示，跳过重复提醒"
            );
            return;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                component = "update_prompt",
                event = "update_prompt_failed",
                stage = "read_shown_state",
                version = version.as_str(),
                operation_id = operation_id.as_str(),
                reason = %logging::safe_error(&error),
                elapsed_ms = logging::elapsed_ms(started),
                "无法读取更新提示记录，下一周期重试"
            );
            return;
        }
    }
    let dispatch_runtime = Arc::clone(&runtime);
    let dispatch_version = version.clone();
    let dispatch_operation = operation_id.clone();
    let delivery = runtime.dispatch(Box::new(move || {
        present_on_ui_thread(dispatch_runtime, dispatch_version, dispatch_operation);
    }));
    match delivery {
        Ok(()) => tracing::debug!(
            component = "update_prompt",
            event = "update_prompt_dispatched",
            version = version.as_str(),
            operation_id = operation_id.as_str(),
            elapsed_ms = logging::elapsed_ms(started),
            "更新提示请求已投递到窗口线程"
        ),
        Err(error) => tracing::warn!(
            component = "update_prompt",
            event = "update_prompt_failed",
            stage = "dispatch",
            version = version.as_str(),
            operation_id = operation_id.as_str(),
            reason = %logging::safe_error(&error),
            elapsed_ms = logging::elapsed_ms(started),
            "无法投递更新提示到后台窗口线程，下一周期重试"
        ),
    }
}

fn present_on_ui_thread(runtime: Arc<dyn PromptRuntime>, version: String, operation_id: String) {
    let started = Instant::now();
    let duplicate = UI.with(|ui| {
        let ui = ui.borrow();
        ui.slot
            .as_ref()
            .is_some_and(|slot| slot.version.as_str() == version && runtime.visible(&slot.window))
    });
    if duplicate {
        tracing::debug!(
            component = "update_prompt",
            event = "update_prompt_skipped",
            stage = "visible_same_version",
            version = version.as_str(),
            operation_id = operation_id.as_str(),
            "同版本更新提示正在显示"
        );
        return;
    }
    let previous = UI.with(|ui| ui.borrow_mut().slot.take());
    if let Some(previous) = previous {
        runtime.hide(&previous.window);
        tracing::info!(
            component = "update_prompt",
            event = "update_prompt_replaced",
            version = version.as_str(),
            previous_version = previous.version.as_str(),
            operation_id = operation_id.as_str(),
            "较新版本提示替换旧提示"
        );
        drop(previous);
    }
    let window = match runtime.create() {
        Ok(window) => window,
        Err(error) => {
            tracing::warn!(
                component = "update_prompt",
                event = "update_prompt_failed",
                stage = "create_window",
                version = version.as_str(),
                operation_id = operation_id.as_str(),
                reason = %logging::safe_error(&error),
                elapsed_ms = logging::elapsed_ms(started),
                "无法创建更新提示窗口，下一周期重试"
            );
            return;
        }
    };
    runtime.theme(&window);
    window.set_version(version.as_str().into());
    window.set_installing(false);
    window.set_error_message("".into());
    let generation = UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        ui.generation = ui.generation.wrapping_add(1);
        ui.generation
    });
    let install_runtime = Arc::clone(&runtime);
    let install_version = version.clone();
    window.on_install_requested(move || {
        install_clicked(&install_runtime, generation, &install_version);
    });
    let close_runtime = Arc::clone(&runtime);
    let close_version = version.clone();
    window.on_close_requested(move || {
        close_clicked(close_runtime.as_ref(), generation, &close_version);
    });
    let native_close_runtime = Arc::clone(&runtime);
    let native_close_version = version.clone();
    window.window().on_close_requested(move || {
        close_clicked(native_close_runtime.as_ref(), generation, &native_close_version);
        slint::CloseRequestResponse::KeepWindowShown
    });
    UI.with(|ui| {
        ui.borrow_mut().slot = Some(PromptSlot {
            generation,
            version: version.clone(),
            window: window.clone_strong(),
            installing: false,
        });
    });
    let confirm_runtime = Arc::clone(&runtime);
    let confirm_version = version.clone();
    let confirm_operation = operation_id.clone();
    let ready = Box::new(move |result| {
        confirm_presentation(
            confirm_runtime.as_ref(),
            generation,
            &confirm_version,
            &confirm_operation,
            started,
            result,
        );
    });
    tracing::info!(
        component = "update_prompt",
        event = "update_prompt_present_requested",
        version = version.as_str(),
        operation_id = operation_id.as_str(),
        "请求显示更新提示并在原生窗口创建后非激活置顶"
    );
    if let Err(error) = runtime.present(&window, ready) {
        confirm_presentation(
            runtime.as_ref(),
            generation,
            &version,
            &operation_id,
            started,
            Err(error),
        );
    }
}

fn confirm_presentation(
    runtime: &dyn PromptRuntime,
    generation: u64,
    version: &str,
    operation_id: &str,
    started: Instant,
    result: Result<bool, String>,
) {
    let current = UI.with(|ui| {
        ui.borrow()
            .slot
            .as_ref()
            .is_some_and(|slot| slot.generation == generation)
    });
    if !current {
        return;
    }
    if !matches!(result, Ok(true)) {
        let (stage, reason) = match result {
            Err(error) => ("present_window", logging::safe_error(&error)),
            _ => ("confirm_visible", "原生窗口未显示".into()),
        };
        tracing::warn!(
            component = "update_prompt",
            event = "update_prompt_failed",
            stage,
            version,
            operation_id,
            reason = %reason,
            elapsed_ms = logging::elapsed_ms(started),
            "更新提示窗口显示失败，未记为已提醒，下一周期重试"
        );
        if let Some(slot) = UI.with(|ui| ui.borrow_mut().slot.take()) {
            runtime.hide(&slot.window);
        }
        return;
    }
    match runtime.mark_prompt_shown(version) {
        Ok(()) => tracing::info!(
            component = "update_prompt",
            event = "update_prompt_shown",
            version,
            operation_id,
            elapsed_ms = logging::elapsed_ms(started),
            "原生更新提示窗口已非激活置顶并记录"
        ),
        Err(error) => tracing::warn!(
            component = "update_prompt",
            event = "update_prompt_failed",
            stage = "mark_shown",
            version,
            operation_id,
            reason = %logging::safe_error(&error),
            elapsed_ms = logging::elapsed_ms(started),
            "更新提示窗口已显示但无法保存提醒记录，下一周期重试"
        ),
    }
}

fn close_clicked(runtime: &dyn PromptRuntime, generation: u64, version: &str) {
    let removed = UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        if ui
            .slot
            .as_ref()
            .is_some_and(|slot| {
                slot.generation == generation && slot.version.as_str() == version && !slot.installing
            })
        {
            ui.slot.take()
        } else {
            None
        }
    });
    match removed {
        Some(slot) => {
            runtime.hide(&slot.window);
            tracing::info!(
                component = "update_prompt",
                event = "update_prompt_dismissed",
                version = version,
                action = "snooze",
                "用户暂不安装更新"
            );
        }
        None => tracing::debug!(
            component = "update_prompt",
            event = "update_prompt_action_rejected",
            action = "close",
            stage = "stale_window",
            version = version,
            "忽略已替换更新提示的关闭操作"
        ),
    }
}

fn install_clicked(runtime: &Arc<dyn PromptRuntime>, generation: u64, version: &str) {
    let outcome = UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        let Some(slot) = ui.slot.as_mut() else {
            return InstallClick::Stale;
        };
        if slot.generation != generation || slot.version.as_str() != version {
            return InstallClick::Stale;
        }
        if slot.installing {
            return InstallClick::Duplicate;
        }
        InstallClick::Current
    });
    match outcome {
        InstallClick::Stale => {
            tracing::debug!(
                component = "update_prompt",
                event = "update_prompt_action_rejected",
                action = "install",
                stage = "stale_window",
                version = version,
                "忽略已替换更新提示的安装点击"
            );
            return;
        }
        InstallClick::Duplicate => {
            tracing::debug!(
                component = "update_prompt",
                event = "update_prompt_install_ignored",
                version = version,
                "忽略重复的立即安装点击"
            );
            return;
        }
        InstallClick::Current => {}
    }
    let permit = match runtime.begin_install() {
        Ok(permit) => permit,
        Err(reason) => {
            tracing::info!(event = "update_prompt_action_rejected", action = "install",
                stage = "intake", version, %reason);
            return;
        }
    };
    UI.with(|ui| {
        if let Some(slot) = ui.borrow_mut().slot.as_mut() {
            slot.installing = true;
            slot.window.set_installing(true);
            slot.window.set_error_message("".into());
        }
    });
    let operation_id = logging::new_operation_id();
    tracing::info!(
        component = "update_prompt",
        event = "update_prompt_install_requested",
        version = version,
        operation_id = operation_id.as_str(),
        "用户点击立即安装"
    );
    let job_runtime = Arc::clone(runtime);
    let job_version = version.to_owned();
    let job_operation = operation_id.clone();
    let spawn = runtime.spawn(
        "jchtools-update-prompt-install",
        Box::new(move || {
            let result = job_runtime.install_detached(&job_version, permit);
            let post_runtime = Arc::clone(&job_runtime);
            let finish_runtime = Arc::clone(&job_runtime);
            let finish_version = job_version.clone();
            let finish_operation = job_operation.clone();
            let delivery = post_runtime.dispatch(Box::new(move || {
                install_finished(
                    finish_runtime.as_ref(),
                    generation,
                    &finish_version,
                    result,
                    &finish_operation,
                );
            }));
            if let Err(error) = delivery {
                tracing::warn!(
                    component = "update_prompt",
                    event = "update_prompt_failed",
                    stage = "deliver_install_result",
                    version = job_version.as_str(),
                    operation_id = job_operation.as_str(),
                    reason = %logging::safe_error(&error),
                    "无法把安装结果送回更新提示窗口"
                );
            }
        }),
    );
    if let Err(error) = spawn {
        tracing::warn!(
            component = "update_prompt",
            event = "update_prompt_failed",
            stage = "spawn_install_worker",
            version = version,
            operation_id = operation_id.as_str(),
            reason = %logging::safe_error(&error),
            "无法启动安装线程"
        );
        install_finished(runtime.as_ref(), generation, version, Err(error), &operation_id);
    }
}

fn install_finished(
    runtime: &dyn PromptRuntime,
    generation: u64,
    version: &str,
    result: Result<(), String>,
    operation_id: &str,
) {
    let matched = UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        let Some(slot) = ui.slot.as_mut() else {
            return false;
        };
        if slot.generation != generation || slot.version.as_str() != version {
            return false;
        }
        slot.installing = false;
        slot.window.set_installing(false);
        // P-17：安装入口只允许磁盘空间不足一种错误；未启动时保留入口，不另设错误提示。
        slot.window.set_error_message("".into());
        true
    });
    if !matched {
        tracing::debug!(
            component = "update_prompt",
            event = "update_prompt_action_rejected",
            action = "install_result",
            stage = "stale_window",
            version = version,
            operation_id = operation_id,
            "忽略已替换更新提示的安装结果"
        );
        return;
    }
    match result {
        Ok(()) => {
            let slot = UI.with(|ui| ui.borrow_mut().slot.take());
            if let Some(slot) = slot {
                runtime.hide(&slot.window);
                drop(slot);
            }
            tracing::info!(
                component = "update_prompt",
                event = "update_prompt_install_launched",
                version = version,
                operation_id = operation_id,
                "更新安装程序已启动"
            );
        }
        Err(error) => tracing::warn!(
            component = "update_prompt",
            event = "update_prompt_install_failed",
            version = version,
            operation_id = operation_id,
            stage = "install",
            reason = %logging::safe_error(&error),
            "无法启动更新安装程序，保留提示窗口以便重试"
        ),
    }
}

#[cfg(test)]
#[path = "protocol/test_events.rs"]
mod test_events;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::result_window::UpdatePromptWindow;
    use slint::ComponentHandle;
    use std::collections::{HashSet, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    type Job = Box<dyn FnOnce() + Send + 'static>;

    #[derive(Default)]
    struct FakeState {
        shown: Mutex<HashSet<String>>,
        read_error: Mutex<Option<String>>,
        mark_error: Mutex<Option<String>>,
        marks: Mutex<Vec<String>>,
        present_results: Mutex<VecDeque<Result<(), String>>>,
        deferred_ready: Mutex<Option<PromptReady>>,
        defer_ready: AtomicBool,
        visible_after_present: AtomicBool,
        visible: AtomicBool,
        show_calls: AtomicUsize,
        hide_calls: AtomicUsize,
        theme_calls: AtomicUsize,
        create_error: Mutex<Option<String>>,
        install_results: Mutex<VecDeque<Result<(), String>>>,
        installs: Mutex<Vec<String>>,
        dispatch_results: Mutex<VecDeque<Result<(), String>>>,
        spawned: Mutex<VecDeque<Job>>,
        spawn_error: Mutex<Option<String>>,
    }

    struct FakeRuntime {
        state: FakeState,
    }

    impl FakeRuntime {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: FakeState {
                    visible_after_present: AtomicBool::new(true),
                    ..FakeState::default()
                },
            })
        }

        fn fail_next_present(&self, reason: &str) {
            self.state
                .present_results
                .lock()
                .unwrap()
                .push_back(Err(reason.into()));
        }

        fn push_install(&self, result: Result<(), String>) {
            self.state.install_results.lock().unwrap().push_back(result);
        }

        fn fail_mark(&self, reason: &str) {
            *self.state.mark_error.lock().unwrap() = Some(reason.into());
        }

        fn clear_mark_failure(&self) {
            *self.state.mark_error.lock().unwrap() = None;
        }

        fn run_next_spawned(&self) -> bool {
            let job = self.state.spawned.lock().unwrap().pop_front();
            job.is_some_and(|job| {
                job();
                true
            })
        }
    }

    impl PromptRuntime for FakeRuntime {
        fn prompt_shown(&self, version: &str) -> Result<bool, String> {
            if let Some(error) = self.state.read_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(self.state.shown.lock().unwrap().contains(version))
        }

        fn mark_prompt_shown(&self, version: &str) -> Result<(), String> {
            if let Some(error) = self.state.mark_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.state.marks.lock().unwrap().push(version.to_owned());
            self.state.shown.lock().unwrap().insert(version.to_owned());
            Ok(())
        }

        fn begin_install(&self) -> Result<Option<InstallPermit>, String> {
            Ok(None)
        }

        fn install_detached(&self, version: &str, _: Option<InstallPermit>) -> Result<(), String> {
            self.state.installs.lock().unwrap().push(version.to_owned());
            self.state
                .install_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        fn create(&self) -> Result<UpdatePromptWindow, String> {
            if let Some(error) = self.state.create_error.lock().unwrap().take() {
                return Err(error);
            }
            UpdatePromptWindow::new().map_err(|error| error.to_string())
        }

        fn theme(&self, _: &UpdatePromptWindow) {
            self.state.theme_calls.fetch_add(1, Ordering::Relaxed);
        }

        fn present(&self, _: &UpdatePromptWindow, ready: PromptReady) -> Result<(), String> {
            self.state.show_calls.fetch_add(1, Ordering::Relaxed);
            self.state
                .present_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))?;
            self.state.visible.store(true, Ordering::Release);
            if self.state.defer_ready.load(Ordering::Acquire) {
                *self.state.deferred_ready.lock().unwrap() = Some(ready);
            } else {
                ready(Ok(self.state.visible_after_present.load(Ordering::Acquire)));
            }
            Ok(())
        }

        fn hide(&self, _: &UpdatePromptWindow) {
            self.state.hide_calls.fetch_add(1, Ordering::Relaxed);
            self.state.visible.store(false, Ordering::Release);
        }

        fn visible(&self, _: &UpdatePromptWindow) -> bool {
            self.state.visible.load(Ordering::Acquire)
        }

        fn dispatch(&self, job: Job) -> Result<(), String> {
            if let Some(result) = self.state.dispatch_results.lock().unwrap().pop_front() {
                return result;
            }
            job();
            Ok(())
        }

        fn spawn(&self, _: &str, job: Job) -> Result<(), String> {
            if let Some(error) = self.state.spawn_error.lock().unwrap().take() {
                return Err(error);
            }
            self.state.spawned.lock().unwrap().push_back(job);
            Ok(())
        }
    }

    struct UiGuard;

    impl UiGuard {
        fn new() -> Self {
            crate::init_model_platform();
            reset_ui();
            Self
        }
    }

    impl Drop for UiGuard {
        fn drop(&mut self) {
            reset_ui();
        }
    }

    fn reset_ui() {
        UI.with(|ui| {
            let mut ui = ui.borrow_mut();
            if let Some(slot) = ui.slot.take() {
                let _ = slot.window.hide();
            }
            ui.generation = 0;
        });
    }

    fn current_window() -> Option<UpdatePromptWindow> {
        UI.with(|ui| {
            ui.borrow()
                .slot
                .as_ref()
                .map(|slot| slot.window.clone_strong())
        })
    }

    // 无前台进程、系统通知被禁用或免打扰时，后台仍只经独立窗口提示，不另发通知。
    #[test]
    fn background_window_shows_without_foreground_or_notifications_and_persists_after_visible() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "1.2.3".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.state.theme_calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.state.marks.lock().unwrap().as_slice(), ["1.2.3"]);
        let window = current_window().unwrap();
        assert_eq!(window.get_version().as_str(), "1.2.3");
        assert!(!window.get_installing());
        assert_eq!(window.get_error_message().as_str(), "");
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_shown")
                && event.field("version") == Some("1.2.3")
        }));

        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "1.2.3".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.state.marks.lock().unwrap().len(), 1);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_skipped")
                && event.field("stage") == Some("already_shown")
        }));
    }

    #[test]
    fn deferred_native_window_is_not_marked_shown_until_it_is_raised() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        runtime.state.defer_ready.store(true, Ordering::Release);

        show_with(runtime.clone(), "2.0.0".into());
        assert!(runtime.state.marks.lock().unwrap().is_empty());
        show_with(runtime.clone(), "2.0.0".into());
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);

        let ready = runtime.state.deferred_ready.lock().unwrap().take().unwrap();
        let (_, events) = test_events::capture(|| ready(Err("SetWindowPos：os error 5".into())));
        assert!(runtime.state.marks.lock().unwrap().is_empty());
        assert!(current_window().is_none());
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("present_window")
                && event.contains("os error 5")
        }));

        show_with(runtime.clone(), "2.0.0".into());
        let ready = runtime.state.deferred_ready.lock().unwrap().take().unwrap();
        ready(Ok(true));
        assert_eq!(runtime.state.marks.lock().unwrap().as_slice(), ["2.0.0"]);
        assert_eq!(current_window().unwrap().get_version().as_str(), "2.0.0");
    }

    #[test]
    fn late_display_result_cannot_close_a_newer_prompt() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        runtime.state.defer_ready.store(true, Ordering::Release);

        show_with(runtime.clone(), "2.0.0".into());
        let old_ready = runtime.state.deferred_ready.lock().unwrap().take().unwrap();
        show_with(runtime.clone(), "2.1.0".into());
        old_ready(Ok(false));

        let ready = runtime.state.deferred_ready.lock().unwrap().take().unwrap();
        ready(Ok(true));
        assert_eq!(current_window().unwrap().get_version().as_str(), "2.1.0");
        assert_eq!(runtime.state.marks.lock().unwrap().as_slice(), ["2.1.0"]);
    }

    #[test]
    fn display_failures_are_logged_unmarked_and_retried_next_cycle() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        *runtime.state.create_error.lock().unwrap() = Some("平台不可用".into());
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "2.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 0);
        assert!(runtime.state.marks.lock().unwrap().is_empty());
        assert!(events.iter().any(|event| {
            event.level() == tracing::Level::WARN
                && event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("create_window")
        }));

        runtime.fail_next_present("显示不可用");
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "2.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert!(runtime.state.marks.lock().unwrap().is_empty());
        assert!(current_window().is_none());
        let failure = events
            .iter()
            .find(|event| {
                event.field("event") == Some("update_prompt_failed")
                    && event.field("stage") == Some("present_window")
            })
            .unwrap();
        assert!(failure.contains("显示不可用"));

        runtime.state.visible_after_present.store(false, Ordering::Release);
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "2.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 2);
        assert!(runtime.state.marks.lock().unwrap().is_empty());
        assert!(current_window().is_none());
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("confirm_visible")
        }));

        runtime.state.visible_after_present.store(true, Ordering::Release);
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "2.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 3);
        assert_eq!(runtime.state.marks.lock().unwrap().as_slice(), ["2.0.0"]);
        assert!(current_window().is_some());
        assert!(events
            .iter()
            .any(|event| event.field("event") == Some("update_prompt_shown")));
    }

    #[test]
    fn mark_failure_keeps_window_dedupes_while_visible_and_retries_after_close() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        runtime.fail_mark("磁盘只读");
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "3.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 0);
        assert!(current_window().is_some());
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("mark_shown")
        }));

        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "3.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_skipped")
                && event.field("stage") == Some("visible_same_version")
        }));

        let window = current_window().unwrap();
        window.invoke_close_requested();
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 1);
        assert!(current_window().is_none());
        assert!(runtime.state.installs.lock().unwrap().is_empty());
        runtime.clear_mark_failure();
        show_with(runtime.clone(), "3.0.0".into());
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 2);
        assert_eq!(runtime.state.marks.lock().unwrap().as_slice(), ["3.0.0"]);
        assert!(current_window().is_some());
    }

    #[test]
    fn close_dismisses_without_install_and_suppresses_same_version() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        show_with(runtime.clone(), "4.0.0".into());
        let window = current_window().unwrap();
        let (_, events) = test_events::capture(|| window.invoke_close_requested());
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 1);
        assert!(runtime.state.installs.lock().unwrap().is_empty());
        assert!(runtime.state.spawned.lock().unwrap().is_empty());
        assert!(current_window().is_none());
        assert!(events
            .iter()
            .any(|event| event.field("event") == Some("update_prompt_dismissed")));

        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "4.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 1);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_skipped")
                && event.field("stage") == Some("already_shown")
        }));
    }

    #[test]
    fn new_version_replaces_prompt_and_stale_actions_cannot_install_or_close_it() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        show_with(runtime.clone(), "5.0.0".into());
        let old = current_window().unwrap();
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "5.1.0".into()));
        assert_eq!(
            runtime.state.marks.lock().unwrap().as_slice(),
            ["5.0.0", "5.1.0"]
        );
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 2);
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 1);
        assert!(events
            .iter()
            .any(|event| event.field("event") == Some("update_prompt_replaced")));
        let current = current_window().unwrap();
        assert_eq!(current.get_version().as_str(), "5.1.0");

        let (_, events) = test_events::capture(|| old.invoke_install_requested());
        assert!(runtime.state.installs.lock().unwrap().is_empty());
        assert!(runtime.state.spawned.lock().unwrap().is_empty());
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_action_rejected")
                && event.field("stage") == Some("stale_window")
        }));
        old.invoke_close_requested();
        assert_eq!(current_window().unwrap().get_version().as_str(), "5.1.0");
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 1);

        current.invoke_install_requested();
        assert!(runtime.run_next_spawned());
        assert_eq!(
            runtime.state.installs.lock().unwrap().as_slice(),
            ["5.1.0"]
        );
        assert!(current_window().is_none());
    }

    #[test]
    fn install_click_runs_async_once_and_success_closes_prompt() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        show_with(runtime.clone(), "6.0.0".into());
        let window = current_window().unwrap();
        let (_, events) = test_events::capture(|| {
            window.invoke_install_requested();
            window.invoke_install_requested();
            window.invoke_close_requested();
        });
        assert!(window.get_installing());
        assert!(current_window().is_some(), "等待启动时关闭不应被当作稍后再说");
        assert!(runtime.state.installs.lock().unwrap().is_empty());
        assert_eq!(runtime.state.spawned.lock().unwrap().len(), 1);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_install_ignored")
        }));
        assert!(runtime.run_next_spawned());
        assert_eq!(
            runtime.state.installs.lock().unwrap().as_slice(),
            ["6.0.0"]
        );
        assert!(current_window().is_none());
        assert_eq!(runtime.state.hide_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn install_failure_keeps_prompt_and_restores_button_without_new_error_ui() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        show_with(runtime.clone(), "7.0.0".into());
        runtime.push_install(Err("安装器仍在运行".into()));
        let window = current_window().unwrap();
        window.invoke_install_requested();
        assert!(runtime.run_next_spawned());
        assert_eq!(runtime.state.installs.lock().unwrap()[0], "7.0.0");
        let kept = current_window().unwrap();
        assert!(!kept.get_installing());
        assert!(kept.get_error_message().is_empty());
        runtime.push_install(Ok(()));
        kept.invoke_install_requested();
        assert!(kept.get_installing());
        assert!(kept.get_error_message().is_empty());
        assert!(runtime.run_next_spawned());
        assert_eq!(runtime.state.installs.lock().unwrap().len(), 2);
        assert!(current_window().is_none());
    }

    #[test]
    fn stale_install_result_does_not_dismiss_replacement_prompt() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        show_with(runtime.clone(), "8.1.0".into());
        let old = current_window().unwrap();
        old.invoke_install_requested();
        show_with(runtime.clone(), "8.2.0".into());
        let (_, events) = test_events::capture(|| assert!(runtime.run_next_spawned()));
        assert_eq!(
            runtime.state.installs.lock().unwrap().as_slice(),
            ["8.1.0"]
        );
        assert_eq!(current_window().unwrap().get_version().as_str(), "8.2.0");
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_action_rejected")
                && event.field("action") == Some("install_result")
        }));
    }

    #[test]
    fn state_read_dispatch_and_spawn_failures_are_logged_and_retryable() {
        let _ui = UiGuard::new();
        let runtime = FakeRuntime::new();
        *runtime.state.read_error.lock().unwrap() = Some("状态文件不可读".into());
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "8.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 0);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("read_shown_state")
        }));

        *runtime.state.read_error.lock().unwrap() = None;
        runtime
            .state
            .dispatch_results
            .lock()
            .unwrap()
            .push_back(Err("事件循环已结束".into()));
        let (_, events) = test_events::capture(|| show_with(runtime.clone(), "8.0.0".into()));
        assert_eq!(runtime.state.show_calls.load(Ordering::Relaxed), 0);
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("dispatch")
        }));

        show_with(runtime.clone(), "8.0.0".into());
        let window = current_window().unwrap();
        *runtime.state.spawn_error.lock().unwrap() = Some("线程不足".into());
        let (_, events) = test_events::capture(|| window.invoke_install_requested());
        assert!(!window.get_installing());
        assert!(window.get_error_message().is_empty());
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_failed")
                && event.field("stage") == Some("spawn_install_worker")
        }));
        assert!(events.iter().any(|event| {
            event.field("event") == Some("update_prompt_install_failed")
        }));
    }
}
