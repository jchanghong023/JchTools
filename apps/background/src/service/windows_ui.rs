//! `Service` 的界面与窗口方法：结果窗暂存/恢复、进度窗、设置窗与状态刷新。

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::ComponentHandle;
use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;

use super::autostart::AutostartValue;
use super::runtime::autostart_value;
use super::{protocol::wide, selection_cancel_is_current};
use super::{ActivityPhase, Command, CopyState, ModelState, Service};
use crate::result_window::{ProgressWindow, ResultWindowHandle, SettingsWindow};

/// 退出确认文案：列出将被安全停止的全部任务。
fn exit_confirmation_text(tasks: &[String]) -> String {
    format!(
        "退出会关闭秒启工具箱的全部窗口，并安全停止以下任务：\n\n• {}\n\n确定退出？",
        tasks.join("\n• "),
    )
}

pub(super) fn confirm_app_exit(tasks: &[String]) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    };
    confirm_exit_with(tasks, |text, title| {
        // SAFETY: 同步读取以 NUL 结尾的宽字符串，没有窗口所有权转移。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_TOPMOST,
            )
        }
    })
}

fn confirm_exit_with(tasks: &[String], ask: impl FnOnce(&[u16], &[u16]) -> i32) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::IDYES;
    let text = wide(&exit_confirmation_text(tasks));
    let title = wide("退出秒启工具箱");
    ask(&text, &title) == IDYES
}

/// 发布成功后图片已属于系统，之后的取消不能撤销成功。
fn cancel_copy_publication(publication: &Mutex<CopyState>) -> bool {
    let mut state = publication
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *state == CopyState::Published {
        return false;
    }
    *state = CopyState::Cancelled;
    true
}

fn request_selection_cancel_with(
    cancel: Arc<AtomicBool>,
    generation_token: Arc<AtomicU64>,
    generation: u64,
    post: impl Fn() -> bool + Send + 'static,
    wait: impl Fn(Duration) + Send + 'static,
) -> Option<impl FnOnce() + Send + 'static> {
    (!post()).then(|| {
        // 遮罩可能还未创建，首次投递落空时在下一拍重试。
        let span = tracing::Span::current();
        move || {
            let _entered = span.enter();
            retry_selection_cancel(
                wait,
                || selection_cancel_is_current(&cancel, &generation_token, generation),
                post,
            );
        }
    })
}

fn retry_selection_cancel(
    wait: impl Fn(Duration),
    is_current: impl Fn() -> bool,
    post: impl Fn() -> bool,
) {
    tracing::debug!(
        event = "ocr_selection_cancel_retry_started",
        "等待选区取消窗口就绪"
    );
    for _ in 0..50 {
        wait(Duration::from_millis(10));
        // 新任务会复位取消标志，旧取消重试不得关闭新任务的选区。
        if !is_current() {
            tracing::debug!(
                event = "ocr_selection_cancel_retry_completed",
                result = "superseded",
                "取消重试被新任务替代"
            );
            break;
        }
        if post() {
            tracing::debug!(
                event = "ocr_selection_cancel_retry_completed",
                result = "delivered",
                "选区取消消息已投递"
            );
            break;
        }
    }
    tracing::debug!(
        event = "ocr_selection_cancel_retry_stopped",
        "选区取消等待线程结束"
    );
}

fn activate_main(request: &str) -> Result<Option<String>, String> {
    use jchtools_foundation::app_exit::ControlEndpoint::Foreground;
    match Foreground.request_if_present(request, Duration::from_secs(1)) {
        Err(reason) => match Foreground.request_if_present("foreground-status", Duration::from_secs(1)) {
            Ok(None) => Ok(None),
            Ok(Some(status)) if status == jchtools_foundation::background_runtime::FOREGROUND_CLOSED => Ok(Some(status)),
            _ => Err(reason),
        },
        result => result,
    }
}

fn open_main_with(
    paused: bool,
    exe: Option<&Path>,
    settings: bool,
    exists: impl FnOnce(&Path) -> bool,
    activate: impl FnOnce(&str) -> Result<Option<String>, String>,
    spawn: impl FnOnce(&mut std::process::Command) -> std::io::Result<u32>,
    notice: impl FnOnce(&str),
) {
    if paused {
        return;
    }
    let span = crate::logging::operation_span("ocr_service", "open_main");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(
        event = "ocr_main_spawn_started",
        settings,
        "请求打开工具箱主界面"
    );
    if let Some(exe) = exe.filter(|exe| exists(exe)) {
        let request = if settings { "settings" } else { "open" };
        tracing::info!(event = "tray_activation_requested", request, executable = %exe.display(), timeout_ms = 1000);
        match activate(request) {
            Ok(Some(status)) if status != jchtools_foundation::background_runtime::FOREGROUND_CLOSED => {
                tracing::info!(event = "tray_activation_accepted", request, elapsed_ms = crate::logging::elapsed_ms(started));
                return;
            }
            Ok(status) => tracing::info!(event = "tray_foreground_absent", request, previous_closed = status.is_some()),
            Err(reason) => {
                tracing::warn!(event = "tray_activation_failed", request,
                    reason = %crate::logging::safe_error(&reason), elapsed_ms = crate::logging::elapsed_ms(started));
                notice("主窗口暂时没有响应，请稍后重试");
                return;
            }
        }
        let request_id = crate::logging::new_operation_id();
        tracing::info!(event = "ocr_main_spawn_request", operation_id = %request_id, request_id = %request_id, attempt = 1, executable = %exe.display(), settings, arguments = if settings { "--settings" } else { "" }, "启动工具箱主程序");
        let mut command = std::process::Command::new(exe);
        // 常驻后台已关闭继承来的管道，不能让新前台再复制相应的标准句柄。
        // 主界面及其安装器仍须能在后台服务退出后继续运行。
        command.creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(directory) = exe.parent() {
            command.current_dir(directory);
        }
        if settings {
            command.arg("--settings");
        }
        match spawn(&mut command) {
            Ok(peer_pid) => tracing::info!(
                event = "ocr_main_spawn_completed",
                operation_id = %request_id,
                request_id = %request_id,
                attempt = 1,
                peer_pid,
                elapsed_ms = crate::logging::elapsed_ms(started),
                "工具箱主界面进程已启动"
            ),
            Err(error) => {
                tracing::error!(event = "ocr_main_spawn_failed", stage = "spawn", operation_id = %request_id, request_id = %request_id, attempt = 1, error_type = ?error.kind(), error_code = ?error.raw_os_error(), elapsed_ms = crate::logging::elapsed_ms(started), "无法启动工具箱主界面");
                notice("无法打开秒启工具箱主界面");
            }
        }
    } else {
        tracing::warn!(
            event = "ocr_main_spawn_failed",
            stage = "resolve_executable",
            error_type = "main_executable_unavailable",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "工具箱主程序位置不可用"
        );
        notice("主程序位置已改变，请重新打开秒启工具箱");
    }
}

/// 不覆盖用户尚未保存的自启修改，但未编辑的草稿应跟随外部状态变化。
fn synced_autostart_draft(draft: bool, previous: bool, enabled: bool) -> Option<bool> {
    (draft == previous).then_some(enabled)
}

fn model_status(model: ModelState) -> &'static str {
    match model {
        ModelState::Uninitialized => "资产尚未初始化",
        ModelState::Loading => "正在加载并预热模型…",
        ModelState::Ready => "模型已就绪",
        ModelState::Error => "模型加载失败",
    }
}

/// 设置面板和控制管道按同一优先级保留首次出现的原因。
fn diagnostic_text<const N: usize>(causes: [Option<&str>; N], separator: char) -> String {
    let mut message = String::new();
    for (index, cause) in causes.iter().copied().enumerate() {
        let Some(text) = cause else { continue };
        if text.is_empty() || causes[..index].contains(&cause) {
            continue;
        }
        if !message.is_empty() {
            message.push(separator);
        }
        message.push_str(text);
    }
    message
}

fn settings_status(
    phase: ActivityPhase,
    exit_error: Option<&str>,
    settings_warning: Option<&str>,
    model_error: Option<&str>,
    autostart_warning: Option<&str>,
) -> (String, bool) {
    let activity = match phase {
        ActivityPhase::Copying => Some("正在处理图片"),
        ActivityPhase::Selecting => Some("正在框选"),
        ActivityPhase::Idle | ActivityPhase::Processing => None,
    };
    let status = diagnostic_text(
        [
            exit_error,
            settings_warning,
            model_error,
            autostart_warning,
            activity,
        ],
        '；',
    );
    let is_error = exit_error.is_some() || model_error.is_some() || autostart_warning.is_some();
    (status, is_error)
}

fn stash_result<W>(
    result: Option<&W>,
    visible: impl FnOnce(&W) -> bool,
    hide: impl FnOnce(&W),
) -> bool {
    if let Some(window) = result.filter(|window| visible(window)) {
        hide(window);
        true
    } else {
        false
    }
}

fn restore_result<W>(result: Option<&W>, stashed: &mut bool, show: impl FnOnce(&W)) {
    if *stashed {
        if let Some(window) = result {
            show(window);
        }
        *stashed = false;
    }
}

fn release_closed<W>(result: &mut Option<W>, stashed: bool, visible: impl FnOnce(&W) -> bool) {
    if !stashed && result.as_ref().is_some_and(|window| !visible(window)) {
        drop(result.take());
    }
}

trait SettingsPresentation {
    fn visible(&self, window: &SettingsWindow) -> bool;
    fn theme(&self, window: &SettingsWindow);
    fn show(&self, window: &SettingsWindow) -> bool;
}

struct NativeSettingsPresentation;

impl SettingsPresentation for NativeSettingsPresentation {
    fn visible(&self, window: &SettingsWindow) -> bool {
        window.window().is_visible()
    }
    fn theme(&self, window: &SettingsWindow) {
        crate::result_window::apply_settings_theme(window);
    }
    fn show(&self, window: &SettingsWindow) -> bool {
        window.show().is_ok()
    }
}

fn show_settings_with<C>(
    state: &mut Option<SettingsWindow>,
    context: &mut C,
    presentation: &impl SettingsPresentation,
    create: impl FnOnce(&C) -> Option<SettingsWindow>,
    prepare_new: impl FnOnce(&mut C, &SettingsWindow),
    notice: impl FnOnce(&C, &str),
) {
    let span = crate::logging::operation_span("ocr_service", "open_settings");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::debug!(event = "ocr_settings_open_started", "请求打开截图设置");
    let (window, reused) = if let Some(window) = state {
        if !presentation.visible(window) {
            window.set_draft_key("".into());
            window.set_autostart_draft(window.get_autostart_enabled());
        }
        presentation.theme(window);
        (window, true)
    } else {
        let Some(window) = create(context) else {
            tracing::error!(
                event = "ocr_settings_open_failed",
                stage = "create_window",
                error_type = "slint_platform",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图设置窗口创建失败"
            );
            notice(context, "截图设置窗口创建失败");
            return;
        };
        let window = state.insert(window);
        prepare_new(context, window);
        (window, false)
    };
    if presentation.show(window) {
        tracing::debug!(
            event = "ocr_settings_open_completed",
            reused,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图设置窗口已显示"
        );
    } else {
        tracing::error!(
            event = "ocr_settings_open_failed",
            stage = if reused {
                "show_existing_window"
            } else {
                "show_new_window"
            },
            error_type = "slint_platform",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图设置窗口显示失败"
        );
    }
}

fn sync_theme(last: &mut Instant, clock: impl Fn() -> Instant, refresh: impl FnOnce()) {
    if clock().duration_since(*last) >= Duration::from_secs(2) {
        refresh();
        *last = clock();
    }
}

fn refresh_desktop_theme<P, R>(
    last: &mut Instant,
    clock: impl Fn() -> Instant,
    settings: Option<(&SettingsWindow, &impl SettingsPresentation)>,
    progress: Option<&P>,
    refresh_progress: impl FnOnce(&P),
    result: Option<&R>,
    refresh_result: impl FnOnce(&R),
) {
    sync_theme(last, clock, || {
        if let Some((window, presentation)) = settings {
            presentation.theme(window);
        }
        if let Some(window) = progress {
            refresh_progress(window);
        }
        if let Some(window) = result {
            refresh_result(window);
        }
    });
}

struct SettingsStatus {
    enabled: bool,
    draft: Option<bool>,
    recognizing: bool,
    loading: bool,
    failed: bool,
    needs_initialization: bool,
    exit_waiting: bool,
    exit_busy: bool,
    force_exit_available: bool,
    message: String,
    is_error: bool,
}

impl Service {
    pub(super) fn task_span(&self) -> tracing::Span {
        #[cfg(feature = "perf-tracing")]
        if let Some(span) = self.perf_task.as_ref() {
            return span.clone();
        }
        self.diagnostic_task
            .as_ref()
            .map_or_else(tracing::Span::none, |(span, _)| span.clone())
    }

    pub(super) fn finish_task(&mut self, result: &'static str, stage: &'static str) {
        #[cfg(feature = "perf-tracing")]
        if let Some(span) = self.perf_task.take() {
            let _entered = span.enter();
            tracing::info!(
                target: "perf",
                event = "screenshot_task_done",
                result,
                stage,
                elapsed_ms = self.diagnostic_task.as_ref()
                    .map_or(0, |(_, started)| crate::logging::elapsed_ms(*started)),
                "截图任务到达终态边界"
            );
        }
        if let Some((span, started)) = self.diagnostic_task.take() {
            let _entered = span.enter();
            if result == "failed" {
                tracing::warn!(
                    event = "ocr_task_failed",
                    result,
                    stage,
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图任务失败"
                );
            } else {
                tracing::info!(
                    event = "ocr_task_completed",
                    result,
                    stage,
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图任务结束"
                );
            }
        }
    }
    /// 任务终态统一收尾：依次结束任务计时日志、回到空闲、隐藏进度窗并恢复
    /// 旧结果；带托盘提示的调用处在 `end_task` 之后自行 `tray.notice(...)`。
    pub(super) fn end_task(&mut self, result: &'static str, stage: &'static str) {
        if let Some(task) = self.copy_task.take() {
            cancel_copy_publication(&task.state);
        }
        self.finish_task(result, stage);
        self.hide_progress();
        self.restore_old();
        self.set_screenshot_phase(ActivityPhase::Idle);
    }

    pub(super) fn set_screenshot_phase(&mut self, phase: ActivityPhase) {
        self.phase = phase;
        self.tray.publish_busy_hint(match phase {
            ActivityPhase::Idle => None,
            ActivityPhase::Selecting => Some("正在框选"),
            ActivityPhase::Processing if self.pending_image.is_some() => Some("等待模型就绪"),
            ActivityPhase::Processing => Some("正在识别"),
            ActivityPhase::Copying => Some("正在处理图片"),
        });
        if phase == ActivityPhase::Selecting {
            self.hide_progress();
        }
    }

    pub(super) fn status(&self) -> Value {
        self.status_with_autostart(&autostart_value())
    }

    /// 状态组装（自启取值由调用方注入）：错误串按 warning → model_error →
    /// autostart_warning 顺序去重拼接。
    pub(super) fn status_with_autostart(
        &self,
        autostart: &Result<AutostartValue, String>,
    ) -> Value {
        use jchtools_foundation::app_identity::{BACKGROUND_SERVICE_PROTOCOL, SHARED_XBERG_PROTOCOL};

        let autostart_warning = match autostart {
            Ok(state) => state.warning(),
            Err(reason) => Some(reason.as_str()),
        };
        let error = diagnostic_text(
            [
                self.settings.warning.as_deref(),
                self.model_error.as_deref(),
                autostart_warning,
            ],
            '\n',
        );
        let error = (!error.is_empty()).then_some(error);
        let accepting = !self.intake_paused();
        json!({"ok":true,"exiting":self.exit_pending.is_some(),"shared_xberg_protocol":SHARED_XBERG_PROTOCOL,"background_service_protocol":BACKGROUND_SERVICE_PROTOCOL,"model":self.model.as_str(),
            "task":match self.phase {
                ActivityPhase::Idle => "idle",
                ActivityPhase::Selecting if self.copy_task.is_some() => "selecting_copy",
                ActivityPhase::Selecting => "selecting",
                ActivityPhase::Copying => "copying",
                ActivityPhase::Processing if self.pending_image.is_some() => "waiting_model",
                ActivityPhase::Processing => "recognizing",
            },
            "hotkey":self.settings.hotkey,"copy_hotkey":self.settings.copy_hotkey,"max_image_bytes":self.settings.max_image_bytes,
            "hotkey_available":accepting && self.tray.ocr_available(&self.settings.hotkey),
            "copy_available":accepting && self.tray.copy_available(&self.settings.copy_hotkey),
            "autostart":matches!(autostart, Ok(AutostartValue::Current)),
            "autostart_corrupt":matches!(autostart, Ok(AutostartValue::Corrupt)),
            "settings_pending":self.pending_hotkey.is_some() || self.pending_copy_hotkey.is_some(),
            "copy_settings_error":self.copy_settings_error,
            "error":error})
    }
    pub(super) fn hide_old(&mut self) {
        jchtools_foundation::perf_span!("screenshot_hide_old_result");
        self.old_result_visible = stash_result(
            self.result.as_ref(),
            ResultWindowHandle::is_visible,
            |result| {
                if let Some(window) = result.as_weak().upgrade() {
                    let _ = window.hide();
                }
            },
        );
    }
    pub(super) fn restore_old(&mut self) {
        restore_result(
            self.result.as_ref(),
            &mut self.old_result_visible,
            |result| {
                if let Some(window) = result.as_weak().upgrade() {
                    let _ = window.show();
                }
            },
        );
    }
    /// O-22/O-29：关闭组件也释放惰性属性缓存；O-20 暂存的隐藏旧结果除外。
    pub(super) fn release_closed_result(&mut self) {
        release_closed(
            &mut self.result,
            self.old_result_visible,
            ResultWindowHandle::is_visible,
        );
    }
    pub(super) fn show_progress(&mut self, stage: &str) -> Result<(), String> {
        self.show_progress_on(
            stage,
            Self::request_selection_cancel,
            crate::result_window::apply_progress_theme,
            |window| window.show().is_ok(),
        )
    }

    pub(super) fn show_ocr_feedback(&mut self, message: &str) {
        if self.show_progress_on(
            message,
            Self::request_selection_cancel,
            crate::result_window::apply_progress_theme,
            |window| {
                window.set_feedback(true);
                window.show().is_ok()
            },
        ).is_err() {
            self.tray.notice(message);
        }
    }

    fn show_progress_on(
        &mut self,
        stage: &str,
        cancel_selection: fn(Arc<AtomicBool>, Arc<AtomicU64>, u64),
        apply_theme: impl FnOnce(&ProgressWindow),
        present: impl FnOnce(&ProgressWindow) -> bool,
    ) -> Result<(), String> {
        jchtools_foundation::perf_span!("screenshot_progress_window");
        let window = if let Some(window) = &mut self.progress {
            window
        } else {
            let window = ProgressWindow::new().map_err(|_| "识别进度窗口创建失败".to_string())?;
            let weak = self.self_weak.clone();
            let cancel = move || {
                if let Some(service) = weak.upgrade() {
                    let mut service = service.borrow_mut();
                    if service.phase == ActivityPhase::Idle {
                        service.hide_progress();
                    } else {
                        service.cancel_recognition_with(cancel_selection);
                    }
                }
            };
            window.on_cancel_requested(cancel.clone());
            window.window().on_close_requested(move || {
                cancel();
                slint::CloseRequestResponse::KeepWindowShown
            });
            self.progress.insert(window)
        };
        apply_theme(window);
        window.set_stage(stage.into());
        window.set_feedback(false);
        window.set_cancelling(false);
        present(window)
            .then_some(())
            .ok_or_else(|| "识别进度窗口显示失败".to_string())
    }

    pub(super) fn hide_progress(&self) {
        if let Some(window) = self.progress.as_ref() {
            let _ = window.hide();
        }
    }
    pub(super) fn request_selection_cancel(
        cancel: Arc<AtomicBool>,
        generation_token: Arc<AtomicU64>,
        generation: u64,
    ) {
        // 重试只发送 WM_DONE，不读取或保存截图内容。
        if let Some(retry) = request_selection_cancel_with(
            cancel,
            generation_token,
            generation,
            crate::capture_win::cancel_selection,
            std::thread::sleep,
        ) {
            std::thread::spawn(retry);
        }
    }
    pub(super) fn cancel_recognition(&mut self) {
        self.cancel_recognition_with(Self::request_selection_cancel);
    }

    fn cancel_recognition_with(
        &mut self,
        cancel_selection: impl FnOnce(Arc<AtomicBool>, Arc<AtomicU64>, u64),
    ) {
        if self.phase == ActivityPhase::Idle {
            return;
        }
        if let Some(task) = self.copy_task.as_ref() {
            if !cancel_copy_publication(&task.state) {
                return;
            }
        }
        let span = self.task_span();
        let _entered = span.enter();
        tracing::info!(
            event = "ocr_cancel_requested",
            stage = if self.pending_image.is_some() {
                "waiting_model"
            } else {
                "capture_or_infer"
            },
            "请求取消截图任务"
        );
        self.cancel.store(true, Ordering::Release);
        // 已发布的任务在上方保持原样；取消不会撤回系统已经接管的图片。
        if self.phase == ActivityPhase::Copying {
            self.end_task("cancelled", "image_copy");
            self.tray.notice("已取消截图复制");
            return;
        }
        // 框选窗口运行在托盘线程的消息循环中；取消请求必须显式投递到
        // 当前选区，否则退出/取消只能等用户再次操作遮罩窗口。
        let generation = self.cancel_generation.load(Ordering::Acquire);
        cancel_selection(
            Arc::clone(&self.cancel),
            Arc::clone(&self.cancel_generation),
            generation,
        );
        if self.pending_image.take().is_some() {
            self.end_task("cancelled", "waiting_model");
            self.tray.notice("已取消识别");
        } else if let Some(window) = self.progress.as_ref() {
            window.set_cancelling(true);
        }
    }
    pub(super) fn open_main(&self, settings: bool) {
        open_main_with(
            self.intake_paused(),
            self.settings.main_exe.as_deref(),
            settings,
            Path::is_file,
            activate_main,
            |command| command.spawn().map(|child| child.id()),
            |notice| self.tray.notice(notice),
        );
    }
    pub(super) fn open_settings(&mut self) {
        self.open_settings_on(
            Path::is_file,
            activate_main,
            |command| command.spawn().map(|child| child.id()),
            |service, notice| service.tray.notice(notice),
            Self::show_local_settings,
        );
    }

    fn open_settings_on(
        &mut self,
        exists: impl Fn(&Path) -> bool,
        activate: impl FnOnce(&str) -> Result<Option<String>, String>,
        spawn: impl FnOnce(&mut std::process::Command) -> std::io::Result<u32>,
        notice: impl FnOnce(&Self, &str),
        fallback: impl FnOnce(&mut Self),
    ) {
        // 本地设置仍可显示退出进度；主界面在退出准备期间不能重启。
        let paused = self.intake_paused();
        let exe = self.settings.main_exe.as_deref();
        if !paused && exe.is_some_and(&exists) {
            open_main_with(paused, exe, true, exists, activate, spawn, |message| {
                notice(self, message);
            });
        } else {
            fallback(self);
        }
    }

    pub(super) fn show_local_settings(&mut self) {
        self.show_local_settings_on(
            &NativeSettingsPresentation,
            |service, window| {
                service.refresh_theme_with(Some(window));
                service.refresh_settings_window(window);
            },
            |service, message| service.tray.notice(message),
        );
    }

    fn show_local_settings_on(
        &mut self,
        presentation: &impl SettingsPresentation,
        initialize: impl FnOnce(&mut Self, &SettingsWindow),
        notice: impl Fn(&Self, &str) + Clone + 'static,
    ) {
        let mut slot = self.settings_window.take();
        show_settings_with(
            &mut slot,
            self,
            presentation,
            |service| service.create_settings(presentation, notice.clone()).ok(),
            initialize,
            |service, message| notice(service, message),
        );
        self.settings_window = slot;
    }

    fn create_settings(
        &self,
        presentation: &impl SettingsPresentation,
        notice: impl Fn(&Self, &str) + Clone + 'static,
    ) -> Result<SettingsWindow, slint::PlatformError> {
        let window = SettingsWindow::new()?;
        presentation.theme(&window);
        let weak = self.self_weak.clone();
        let show_error = notice.clone();
        window.on_save_settings(move |hotkey| {
            let Some(service) = weak.upgrade() else {
                return false;
            };
            let mut service = service.borrow_mut();
            match service.save_settings(&hotkey) {
                Ok(()) => true,
                Err(reason) => {
                    show_error(&service, &reason);
                    false
                }
            }
        });
        let weak = self.self_weak.clone();
        window.on_save_autostart(move |enabled| {
            let Some(service) = weak.upgrade() else {
                return;
            };
            let mut service = service.borrow_mut();
            if let Err(reason) = service.save_autostart(enabled) {
                notice(&service, &reason);
            }
        });
        // 热键录制主键归一化（O-14）：Shift+符号反向映射在 Rust 侧实现并单测，
        // slint 的录制处理经此回调取回原键（与主程序 gui.rs 同表）。
        window.on_normalize_shift_key(|shift, key| {
            crate::result_window::normalize_shift_key(shift, &key).into()
        });
        let sender = self.commands.clone();
        window.on_retry_model(move || {
            let _ = sender.send(Command::RetryModel);
        });
        let sender = self.commands.clone();
        window.on_initialize_assets(move || {
            let _ = sender.send(Command::InitializeAssets);
        });
        let sender = self.commands.clone();
        window.on_cancel_recognition(move || {
            let _ = sender.send(Command::CancelRecognition);
        });
        let sender = self.commands.clone();
        window.on_exit_service(move || {
            let _ = sender.send(Command::ExitRequested);
        });
        let sender = self.commands.clone();
        window.on_force_exit_service(move || {
            let _ = sender.send(Command::ForceExitRequested);
        });
        let sender = self.commands.clone();
        window.on_close_requested(move || {
            let _ = sender.send(Command::CloseSettings);
        });
        let sender = self.commands.clone();
        window.window().on_close_requested(move || {
            let _ = sender.send(Command::CloseSettings);
            slint::CloseRequestResponse::KeepWindowShown
        });
        Ok(window)
    }
    pub(super) fn refresh_theme_if_due(&mut self) {
        self.refresh_theme_with(None);
    }

    fn refresh_theme_with(&mut self, opening: Option<&SettingsWindow>) {
        refresh_desktop_theme(
            &mut self.last_theme_sync,
            Instant::now,
            opening
                .or(self.settings_window.as_ref())
                .map(|window| (window, &NativeSettingsPresentation)),
            self.progress.as_ref(),
            crate::result_window::apply_progress_theme,
            self.result.as_ref(),
            ResultWindowHandle::refresh_theme,
        );
    }
    pub(super) fn refresh_settings(&mut self) {
        self.refresh_theme_if_due();
        if let Some(window) = self.settings_window.as_ref() {
            self.refresh_settings_window(window);
        }
    }

    fn refresh_settings_window(&self, window: &SettingsWindow) {
        self.refresh_settings_window_with(window, &autostart_value());
    }

    fn refresh_settings_window_with(
        &self,
        window: &SettingsWindow,
        autostart: &Result<AutostartValue, String>,
    ) {
        window.set_hotkey_label(self.settings.hotkey.as_str().into());
        window.set_model_status(model_status(self.model).into());
        let status = self.settings_status(
            autostart,
            window.get_autostart_draft(),
            window.get_autostart_enabled(),
        );
        if let Some(draft) = status.draft {
            window.set_autostart_draft(draft);
        }
        window.set_autostart_enabled(status.enabled);
        window.set_recognizing(status.recognizing);
        window.set_model_loading(status.loading);
        window.set_model_failed(status.failed);
        window.set_needs_initialization(status.needs_initialization);
        window.set_exit_waiting(status.exit_waiting);
        window.set_exit_busy(status.exit_busy);
        window.set_force_exit_available(status.force_exit_available);
        window.set_status_error(status.is_error);
        window.set_status_message(status.message.into());
    }

    fn settings_status(
        &self,
        autostart: &Result<AutostartValue, String>,
        draft: bool,
        previous: bool,
    ) -> SettingsStatus {
        let enabled = matches!(autostart, Ok(AutostartValue::Current));
        let autostart_warning = match autostart {
            Ok(state) => state.warning(),
            Err(reason) => Some(reason.as_str()),
        };
        let (message, is_error) = if let Some(progress) =
            self.exit_progress.as_deref().filter(|_| self.exit_error.is_none())
        {
            (progress.into(), false)
        } else {
            settings_status(
                self.phase,
                self.exit_error.as_deref(),
                self.settings.warning.as_deref(),
                self.model_error.as_deref(),
                autostart_warning,
            )
        };
        SettingsStatus {
            enabled,
            draft: synced_autostart_draft(draft, previous, enabled),
            recognizing: self.phase != ActivityPhase::Idle,
            loading: self.model == ModelState::Loading,
            failed: self.model == ModelState::Error,
            needs_initialization: matches!(
                self.model,
                ModelState::Uninitialized | ModelState::Error
            ),
            exit_waiting: self.exit_pending.is_some(),
            exit_busy: self.intake_paused() && self.exit_error.is_none(),
            force_exit_available: self.can_force_exit(),
            message,
            is_error,
        }
    }
}

#[cfg(test)]
#[path = "protocol/test_events.rs"]
mod test_events;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        cancel_copy_publication, confirm_exit_with, model_status, open_main_with,
        retry_selection_cancel, selection_cancel_is_current, settings_status,
        synced_autostart_draft, ActivityPhase, AtomicBool, AtomicU64, CopyState, Duration,
        ModelState, Mutex, Ordering, Path,
    };
    use crate::capture_win::BgrImage;
    use crate::service::{service_fixture, CopyTask};
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::rc::Rc;
    use std::sync::Arc;

    use slint::ComponentHandle;
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDNO, IDYES};

    #[test]
    fn exit_needs_affirmative_answer_after_listing_running_tasks() {
        let tasks = ["截图识别".into(), "「任务」📎".into()];
        for (reply, should_exit) in [(IDYES, true), (IDNO, false), (IDCANCEL, false), (0, false)] {
            assert_eq!(
                confirm_exit_with(&tasks, |prompt, title| {
                    let decode = |text: &[u16]| {
                        assert_eq!(text.last(), Some(&0));
                        String::from_utf16(&text[..text.len() - 1]).unwrap()
                    };
                    assert_eq!(decode(title), "退出秒启工具箱");
                    assert!(decode(prompt).contains("\n• 截图识别\n• 「任务」📎\n"));
                    reply
                }),
                should_exit
            );
        }
    }

    #[test]
    fn copy_cancellation_cannot_retract_a_published_image() {
        let state = Mutex::new(CopyState::Active);
        assert!(cancel_copy_publication(&state));
        assert_eq!(*state.lock().unwrap(), CopyState::Cancelled);
        assert!(cancel_copy_publication(&state));
        assert_eq!(*state.lock().unwrap(), CopyState::Cancelled);

        let published = Mutex::new(CopyState::Published);
        assert!(!cancel_copy_publication(&published));
        assert_eq!(*published.lock().unwrap(), CopyState::Published);
    }

    #[test]
    fn selection_cancel_retries_until_delivery_but_never_targets_the_next_task() {
        let generation = AtomicU64::new(7);
        let cancel = AtomicBool::new(true);
        let attempts = Cell::new(0);
        let is_current = || selection_cancel_is_current(&cancel, &generation, 7);
        assert!(super::request_selection_cancel_with(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicU64::new(7)),
            7,
            || true,
            |_| panic!("已送达不再重试"),
        )
        .is_none());
        let count = Arc::new(AtomicU64::new(0));
        let retry = super::request_selection_cancel_with(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicU64::new(7)),
            7,
            {
                let count = Arc::clone(&count);
                move || count.fetch_add(1, Ordering::Relaxed) == 3
            },
            |_| {},
        )
        .unwrap();
        retry();
        assert_eq!(count.load(Ordering::Relaxed), 4);
        retry_selection_cancel(
            |_| generation.store(8, Ordering::Release),
            is_current,
            || panic!("过期取消不能投递到新任务"),
        );
        generation.store(7, Ordering::Release);
        retry_selection_cancel(
            |_| cancel.store(false, Ordering::Release),
            is_current,
            || panic!("取消标志复位后不得投递"),
        );
        cancel.store(true, Ordering::Release);
        attempts.set(0);
        retry_selection_cancel(
            |_| {},
            is_current,
            || {
                attempts.set(attempts.get() + 1);
                false
            },
        );
        assert_eq!(attempts.get(), 50);
    }

    #[test]
    fn settings_show_activity_and_priority_without_erasing_the_users_autostart_edit() {
        use ActivityPhase::{Copying, Idle, Processing, Selecting};
        assert_eq!(
            settings_status(
                Copying,
                Some("退出失败"),
                Some("配置提示"),
                Some("模型出错"),
                Some("配置提示")
            ),
            ("退出失败；配置提示；模型出错；正在处理图片".into(), true)
        );
        assert_eq!(
            settings_status(
                Selecting,
                Some("无法退出"),
                Some("不可用"),
                Some("不可用"),
                Some("无法退出")
            ),
            ("无法退出；不可用；正在框选".into(), true)
        );
        assert_eq!(
            settings_status(Selecting, None, None, None, None),
            ("正在框选".into(), false)
        );
        assert_eq!(
            settings_status(Idle, None, Some("配置提示"), None, None),
            ("配置提示".into(), false)
        );
        assert_eq!(
            settings_status(Processing, None, None, None, Some("注册异常")),
            ("注册异常".into(), true)
        );
        for (model, label) in [
            (ModelState::Uninitialized, "资产尚未初始化"),
            (ModelState::Loading, "正在加载并预热模型…"),
            (ModelState::Ready, "模型已就绪"),
            (ModelState::Error, "模型加载失败"),
        ] {
            assert_eq!(model_status(model), label);
        }
        assert_eq!(synced_autostart_draft(false, false, true), Some(true));
        assert_eq!(synced_autostart_draft(true, true, false), Some(false));
        assert_eq!(synced_autostart_draft(false, true, true), None);
        assert_eq!(synced_autostart_draft(true, false, false), None);
    }

    #[test]
    fn task_terminal_logs_are_classified_and_not_duplicated() {
        use super::test_events::capture;
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        let (_, events) = capture(|| {
            for (result, stage) in [("failed", "read_pixels"), ("cancelled", "selection")] {
                service.phase = ActivityPhase::Selecting;
                service.diagnostic_task =
                    Some((tracing::info_span!("ocr_task"), std::time::Instant::now()));
                #[cfg(feature = "perf-tracing")]
                {
                    service.perf_task = Some(tracing::info_span!("screenshot_task"));
                }
                service.end_task(result, stage);
                // 重复边界不应重复发布或改写终态。
                service.finish_task("failed", "duplicate");
                assert_eq!(service.phase, ActivityPhase::Idle);
            }
        });
        let terminal: Vec<_> = events
            .iter()
            .filter(|event| {
                matches!(
                    event.field("event"),
                    Some("ocr_task_failed" | "ocr_task_completed")
                )
            })
            .map(|event| {
                assert!(!event.contains("duplicate"));
                (event.level(), event.field("result"), event.field("stage"))
            })
            .collect();
        assert_eq!(
            terminal,
            [
                (tracing::Level::WARN, Some("failed"), Some("read_pixels")),
                (tracing::Level::INFO, Some("cancelled"), Some("selection")),
            ]
        );
    }

    #[test]
    fn cancellation_releases_pending_screenshot_but_waits_for_inflight_recognition() {
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        service.cancel_recognition_with(|_, _, _| panic!("空闲时不能取消其他截图"));
        assert!(!service.cancel.load(Ordering::Acquire));

        service.phase = ActivityPhase::Processing;
        service.cancel_generation.store(23, Ordering::Release);
        service.pending_image = Some((
            BgrImage::from_vec(1, 1, vec![1, 2, 3]).unwrap(),
            (0, 0, 12, 20),
        ));
        let observed_generation = Cell::new(None);
        service.cancel_recognition_with(|cancel, generation, current| {
            assert!(selection_cancel_is_current(&cancel, &generation, current));
            observed_generation.set(Some(current));
        });
        assert_eq!(observed_generation.get(), Some(23));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(service.pending_image.is_none());

        service.cancel.store(false, Ordering::Release);
        service.phase = ActivityPhase::Processing;
        crate::init_model_platform();
        let service = Rc::new(RefCell::new(service));
        let window = {
            let mut state = service.borrow_mut();
            state.self_weak = Rc::downgrade(&service);
            state
                .show_progress_on(
                    "识别中",
                    |cancel, generation, current| {
                        assert!(selection_cancel_is_current(&cancel, &generation, current));
                    },
                    |_| {},
                    |_| true,
                )
                .unwrap();
            state.progress.as_ref().unwrap().clone_strong()
        };
        window.invoke_cancel_requested();
        let service = service.borrow();
        assert_eq!(service.phase, ActivityPhase::Processing);
        assert!(service.cancel.load(Ordering::Acquire));
        assert!(window.get_cancelling());
        assert_eq!(window.get_stage().as_str(), "识别中");
    }

    #[test]
    fn published_copy_keeps_its_task_until_application_receives_completion() {
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        service.phase = ActivityPhase::Copying;
        let state = Arc::new(Mutex::new(CopyState::Published));
        service.copy_task = Some(CopyTask {
            generation: 4,
            max_image_bytes: 1024,
            sequence: 1,
            state: Arc::clone(&state),
        });
        service.cancel_recognition_with(|_, _, _| panic!("截图复制不投递 OCR 取消"));
        assert_eq!(service.phase, ActivityPhase::Copying);
        assert!(service.copy_task.is_some());
        assert!(!service.cancel.load(Ordering::Acquire));
        assert_eq!(*state.lock().unwrap(), CopyState::Published);

        // 下一轮复制尚未取得剪贴板，可被取消并回到空闲。
        let next_state = Arc::new(Mutex::new(CopyState::Active));
        service.copy_task = Some(CopyTask {
            generation: 5,
            max_image_bytes: 1024,
            sequence: 2,
            state: Arc::clone(&next_state),
        });
        service.cancel_recognition_with(|_, _, _| panic!("截图复制不投递 OCR 取消"));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(service.copy_task.is_none());
        assert_eq!(*next_state.lock().unwrap(), CopyState::Cancelled);
        assert_eq!(*state.lock().unwrap(), CopyState::Published);
    }

    #[test]
    fn status_reports_corrupt_autostart_without_repeating_configuration_warning() {
        use super::AutostartValue;

        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        service.phase = ActivityPhase::Selecting;
        service.model = ModelState::Ready;
        let corrupt = service.status_with_autostart(&Ok(AutostartValue::Corrupt));
        assert_eq!(corrupt["task"], "selecting");
        let copy = CopyTask {
            generation: 1,
            max_image_bytes: 1000,
            sequence: 0,
            state: Arc::new(Mutex::new(CopyState::Active)),
        };
        service.copy_task = Some(copy);
        assert_eq!(service.status_with_autostart(&Ok(AutostartValue::Absent))["task"], "selecting_copy");
        service.copy_task = None;
        service.phase = ActivityPhase::Processing;
        service.model = ModelState::Loading;
        service.pending_image = Some((
            BgrImage::from_vec(1, 1, vec![1, 2, 3]).unwrap(),
            (0, 0, 12, 20),
        ));
        assert_eq!(service.status_with_autostart(&Ok(AutostartValue::Absent))["task"], "waiting_model");
        service.pending_image = None;
        assert_eq!(service.status_with_autostart(&Ok(AutostartValue::Absent))["task"], "recognizing");
        assert_eq!(corrupt["model"], "ready");
        assert_eq!(corrupt["autostart"], false);
        assert_eq!(corrupt["autostart_corrupt"], true);
        let warning = corrupt["error"].as_str().unwrap();
        service.settings.warning = Some(warning.into());
        service.model_error = Some("模型不匹配".into());
        let status = service.status_with_autostart(&Ok(AutostartValue::Corrupt));
        assert_eq!(status["error"], format!("{warning}\n模型不匹配"));
        let valid = service.status_with_autostart(&Ok(AutostartValue::Current));
        assert_eq!(valid["autostart"], true);
        let failed = service.status_with_autostart(&Err("无法查询自启".into()));
        assert_eq!(
            failed["error"],
            format!("{warning}\n模型不匹配\n无法查询自启")
        );
        let repeated = service.status_with_autostart(&Err("模型不匹配".into()));
        assert_eq!(repeated["error"], format!("{warning}\n模型不匹配"));
    }

    #[test]
    fn stashed_ocr_text_is_restored_but_independently_closed_text_is_released() {
        use super::{release_closed, restore_result, stash_result};

        let mut result = Some((Cell::new(true), String::from("内容  42")));
        let visible = |w: &(Cell<bool>, String)| w.0.get();
        let mut stashed = stash_result(result.as_ref(), visible, |window| window.0.set(false));
        release_closed(&mut result, stashed, visible);
        let window = result.as_ref().unwrap();
        assert!(!window.0.get());
        assert_eq!(window.1, "内容  42");
        restore_result(result.as_ref(), &mut stashed, |w| w.0.set(true));
        assert!(!stashed);
        assert!(result.as_ref().is_some_and(visible));
        release_closed(&mut result, stashed, visible);
        result.as_ref().unwrap().0.set(false);
        assert!(!stash_result(result.as_ref(), visible, |_| panic!(
            "已经隐藏"
        )));
        release_closed(&mut result, stashed, visible);
        assert!(result.is_none());
        restore_result(result.as_ref(), &mut stashed, |_| {
            panic!("不应重显示已关结果")
        });
    }

    #[test]
    fn progress_reuses_failed_presentation_and_clears_the_old_cancellation_state() {
        crate::init_model_platform();
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        let cancel = |_, _, _| panic!("重新显示不能取消识别");
        let failed_show = service.show_progress_on("等待模型", cancel, |_| {}, |_| false);
        assert_eq!(failed_show.unwrap_err(), "识别进度窗口显示失败");
        let window = service.progress.as_ref().unwrap();
        let previous = window.as_weak();
        assert_eq!(window.get_stage().as_str(), "等待模型");
        window.set_cancelling(true);

        service
            .show_progress_on(
                "识别中",
                cancel,
                |_| {},
                |window| {
                    assert_eq!(window.get_stage().as_str(), "识别中");
                    assert!(!window.get_cancelling());
                    true
                },
            )
            .unwrap();
        assert_eq!(previous.upgrade().unwrap().get_stage().as_str(), "识别中");
    }

    #[derive(Default)]
    struct Presentation {
        visible: Cell<bool>,
        theme_updates: Cell<usize>,
        fail: bool,
    }

    impl super::SettingsPresentation for Presentation {
        fn visible(&self, _: &super::SettingsWindow) -> bool {
            self.visible.get()
        }
        fn theme(&self, _: &super::SettingsWindow) {
            self.theme_updates.set(self.theme_updates.get() + 1);
        }
        fn show(&self, _: &super::SettingsWindow) -> bool {
            if self.fail {
                return false;
            }
            self.visible.set(true);
            true
        }
    }

    #[test]
    fn settings_reopen_retains_visible_draft_and_resets_hidden_draft() {
        use super::{show_settings_with, SettingsWindow};
        crate::init_model_platform();
        let mut presentation = Presentation::default();
        let mut slot = None;
        let mut notification = String::new();
        show_settings_with(
            &mut slot,
            &mut (),
            &presentation,
            |_| None,
            |_, _| panic!("创建失败"),
            |_, text| notification.push_str(text),
        );
        assert_eq!(notification, "截图设置窗口创建失败");
        assert!(slot.is_none());
        for (reused, visible, fail) in [
            (false, false, true),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            presentation.fail = fail;
            presentation.visible.set(visible);
            if let Some(window) = &slot {
                window.set_draft_key("Ctrl+Shift+7".into());
                window.set_autostart_draft(false);
            }
            let (_, events) = super::test_events::capture(|| {
                show_settings_with(
                    &mut slot,
                    &mut (),
                    &presentation,
                    |_| {
                        assert!(!reused);
                        SettingsWindow::new().ok()
                    },
                    |_, window| {
                        window.set_draft_key("Ctrl+Shift+1".into());
                        window.set_autostart_enabled(true);
                    },
                    |_, _| panic!("有可复用设置状态时不得报告创建失败"),
                );
            });
            if fail {
                let failure = events
                    .iter()
                    .find(|event| event.field("event") == Some("ocr_settings_open_failed"))
                    .unwrap();
                assert_eq!(
                    failure.field("stage"),
                    Some(if reused {
                        "show_existing_window"
                    } else {
                        "show_new_window"
                    })
                );
            }
            let window = slot.as_ref().unwrap();
            assert_eq!(window.get_autostart_draft(), reused && !visible);
            assert_eq!(
                window.get_draft_key().as_str(),
                if visible {
                    "Ctrl+Shift+7"
                } else if reused {
                    ""
                } else {
                    "Ctrl+Shift+1"
                }
            );
        }

        let result_theme = Cell::new(0);
        let progress_theme = Cell::new(0);
        let start = std::time::Instant::now();
        let mut last = start;
        let settings = slot.as_ref().unwrap();
        let previous = presentation.theme_updates.get();
        for elapsed in [1, 2] {
            let now = start + Duration::from_secs(elapsed);
            super::refresh_desktop_theme(
                &mut last,
                || now,
                Some((settings, &presentation)),
                Some(&progress_theme),
                |theme| theme.set(theme.get() + 1),
                Some(&result_theme),
                |theme| theme.set(theme.get() + 1),
            );
            let refreshed = usize::from(elapsed == 2);
            assert_eq!(presentation.theme_updates.get(), previous + refreshed);
            assert_eq!(progress_theme.get(), refreshed);
            assert_eq!(result_theme.get(), refreshed);
        }
    }

    #[test]
    fn settings_distinguish_idle_loading_from_a_failed_busy_recognition() {
        use super::AutostartValue;
        crate::init_model_platform();
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        service.model = ModelState::Loading;
        service.show_local_settings_on(
            &Presentation::default(),
            |service, window| {
                service.refresh_settings_window_with(window, &Ok(AutostartValue::Current));
            },
            |_, reason| panic!("打开设置不应报错：{reason}"),
        );
        let window = service.settings_window.as_ref().unwrap().clone_strong();
        assert!(window.get_model_loading() && window.get_autostart_enabled());
        assert!(!window.get_recognizing() && !window.get_needs_initialization());
        assert!(window.get_autostart_draft());

        // 未保存的关闭自启草稿不得在下一次轮询中被覆盖。
        window.set_autostart_draft(false);
        service.refresh_settings_window_with(&window, &Ok(AutostartValue::Current));
        assert!(!window.get_autostart_draft() && window.get_autostart_enabled());

        service.model = ModelState::Error;
        service.model_error = Some("模型与当前版本不兼容".into());
        service.phase = ActivityPhase::Copying;
        service.exit_pending = Some(std::time::Instant::now());
        service.refresh_settings_window_with(&window, &Err("登录启动读取失败".into()));
        assert!(window.get_model_failed() && window.get_recognizing());
        assert!(window.get_needs_initialization() && window.get_exit_waiting());
        assert!(!window.get_model_loading() && !window.get_autostart_enabled());
        assert!(window.get_status_error());
        assert_eq!(
            window.get_status_message().as_str(),
            "模型与当前版本不兼容；登录启动读取失败；正在处理图片"
        );
    }

    #[test]
    fn theme_changes_are_polled_at_two_seconds_not_at_every_refresh() {
        use super::sync_theme;
        use std::time::Instant;

        let initial = Instant::now();
        let mut last = initial;
        let now = Cell::new(initial);
        let native_dark = Cell::new(true);
        let shown_dark = Cell::new(false);
        for (ms, dark, expected) in [
            (1999, true, false),
            (2000, true, true),
            (3999, false, true),
            (4000, false, false),
        ] {
            native_dark.set(dark);
            now.set(initial + Duration::from_millis(ms));
            sync_theme(
                &mut last,
                || now.get(),
                || shown_dark.set(native_dark.get()),
            );
            assert_eq!(shown_dark.get(), expected);
        }
    }

    #[test]
    fn settings_use_the_main_process_only_while_it_can_accept_requests() {
        let executable = Path::new(r"C:\toolbox\toolbox.exe");
        let root = tempfile::tempdir().unwrap();
        let (mut service, _, _) = service_fixture(root.path());
        service.settings.main_exe = Some(executable.to_path_buf());
        for (paused, exists) in [(false, true), (false, false), (true, true)] {
            service.exit_preparing = paused;
            let local = Cell::new(false);
            let child_settings = Cell::new(false);
            service.open_settings_on(
                |_| {
                    assert!(!paused, "退出时不得查找主程序");
                    exists
                },
                |request| {
                    assert_eq!(request, "settings");
                    Ok(None)
                },
                |command| {
                    assert_eq!(command.get_program(), executable.as_os_str());
                    child_settings.set(command.get_args().eq([OsStr::new("--settings")]));
                    Ok(7)
                },
                |_, reason| panic!("不应提示启动失败：{reason}"),
                |_| local.set(true),
            );
            assert_eq!(child_settings.get(), !paused && exists);
            assert_eq!(local.get(), paused || !exists);
        }
    }

    #[test]
    fn settings_rejects_busy_and_conflicting_hotkeys_without_losing_the_draft() {
        crate::init_model_platform();
        let root = tempfile::tempdir().unwrap();
        let (mut state, _, _) = service_fixture(root.path());
        state.settings.hotkey = "Ctrl+Shift+8".into();
        state.settings.copy_hotkey = "Ctrl+Shift+7".into();
        state.phase = ActivityPhase::Processing;
        let service = Rc::new(RefCell::new(state));
        service.borrow_mut().self_weak = Rc::downgrade(&service);

        let warnings = Rc::new(RefCell::new(Vec::new()));
        let window = service
            .borrow()
            .create_settings(&Presentation::default(), {
                let warnings = Rc::clone(&warnings);
                move |_, reason| warnings.borrow_mut().push(reason.to_owned())
            })
            .unwrap();
        let key = window.invoke_normalize_shift_key(true, "&".into());
        assert_eq!(key.as_str(), "7");
        window.set_draft_key(format!("Ctrl+Shift+{key}").into());
        assert!(!window.invoke_save_settings(window.get_draft_key()));
        service.borrow_mut().phase = ActivityPhase::Idle;
        assert!(!window.invoke_save_settings(window.get_draft_key()));
        assert_eq!(window.get_draft_key().as_str(), "Ctrl+Shift+7");
        assert_eq!(service.borrow().settings.hotkey, "Ctrl+Shift+8");
        assert_eq!(
            warnings.borrow().as_slice(),
            [
                "请等待当前截图任务结束后保存设置",
                "OCR 与图片复制快捷键不能相同；原设置保持有效",
            ]
        );
        drop(service);
        assert!(!window.invoke_save_settings(window.get_draft_key()));
        assert_eq!(warnings.borrow().len(), 2);
    }

    #[test]
    fn tray_wakes_the_owned_window_without_spawning_a_forwarding_process() {
        for (settings, message) in [(false, "open"), (true, "settings")] {
            let delivered = Cell::new(false);
            open_main_with(
                false, Some(Path::new(r"C:\应用\JchTools.exe")), settings, |_| true,
                |request| {
                    assert_eq!(request, message);
                    delivered.set(true);
                    Ok(Some(String::new()))
                },
                |_| panic!("已有主窗口，不能另启进程"),
                |_| panic!("已唤醒当前窗口"),
            );
            assert!(delivered.get());
        }
    }

    #[test]
    fn uncertain_window_ownership_never_launches_a_second_instance() {
        let notice = Cell::new(false);
        open_main_with(
            false, Some(Path::new(r"C:\应用\JchTools.exe")), false, |_| true,
            |_| Err("归属未确认".into()),
            |_| panic!("不能绕过单实例校验"),
            |_| notice.set(true),
        );
        assert!(notice.get());
    }

    #[test]
    fn main_launch_uses_settings_argument_and_reports_missing_vs_failed_executable() {
        let path = Path::new(r"C:\toolbox\toolbox.exe");
        let notice = Cell::new(None);
        for (settings, fail) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_, logs) = crate::service::record_test_logs(|| {
                open_main_with(
                    false,
                    Some(path),
                    settings,
                    |_| true,
                    |request| {
                        assert_eq!(request, if settings { "settings" } else { "open" });
                        Ok(None)
                    },
                    |command| {
                        assert_eq!(command.get_program(), path.as_os_str());
                        assert_eq!(command.get_current_dir(), path.parent());
                        let args = command.get_args().collect::<Vec<_>>();
                        if settings {
                            assert_eq!(args, [OsStr::new("--settings")]);
                        } else {
                            assert!(args.is_empty());
                        }
                        if fail {
                            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                        } else {
                            Ok(7)
                        }
                    },
                    |text| notice.set(Some(text.to_owned())),
                )
            });
            let request = logs
                .iter()
                .find(|log| {
                    log.get("event")
                        .is_some_and(|v| v == "ocr_main_spawn_request")
                })
                .unwrap();
            let terminal = logs
                .iter()
                .find(|log| {
                    log.get("event").is_some_and(|v| {
                        v == if fail {
                            "ocr_main_spawn_failed"
                        } else {
                            "ocr_main_spawn_completed"
                        }
                    })
                })
                .unwrap();
            assert_eq!(
                request["arguments"],
                if settings { "--settings" } else { "" }
            );
            assert_eq!(request["request_id"], terminal["request_id"]);
            if fail {
                assert_eq!(terminal["stage"], "spawn");
            } else {
                assert_eq!(terminal["peer_pid"], "7");
            }
            assert_eq!(
                notice.take().as_deref(),
                fail.then_some("无法打开秒启工具箱主界面")
            );
        }
        open_main_with(
            false,
            Some(path),
            false,
            |_| false,
            |_| panic!("无效路径不能请求其他安装"),
            |_| panic!("不存在的主程序不能启动"),
            |text| notice.set(Some(text.to_owned())),
        );
        assert_eq!(
            notice.take().as_deref(),
            Some("主程序位置已改变，请重新打开秒启工具箱")
        );
        open_main_with(
            true,
            Some(path),
            false,
            |_| panic!("准备退出时不解析路径"),
            |_| panic!("准备退出时不激活窗口"),
            |_| panic!("准备退出时不启动主界面"),
            |_| panic!("准备退出不应报告主程序位置异常"),
        );
    }
}
