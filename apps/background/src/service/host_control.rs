//! 会话宿主的控制入口、登录设置、托盘及退出和维护交接。

use std::io;
use std::sync::{mpsc, TryLockError};
use std::time::{Duration, Instant};

use jchtools_foundation::app_exit::{coordinate_progress, ExitGuard};
use serde_json::{json, Value};
use slint::ComponentHandle;

use super::autostart::{autostart_update_required, AutostartValue};
use super::inference::finish_worker_stop;
use super::runtime::{autostart_value, set_autostart};
use super::update::Updates;
use super::windows_ui::confirm_app_exit;
use super::{protocol, ActivityPhase, Command, CopyState, ModelState, Service, Work};

type ExitReply = mpsc::SyncSender<Result<(), String>>;

fn spawn_service_job(name: &str, job: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let span = tracing::Span::current();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _entered = span.enter();
            job();
        })
        .map(|_| ())
}

trait ExitCoordinator {
    fn coordinate(
        &self,
        tasks: impl FnOnce() -> Result<Vec<String>, String>,
        confirm: impl FnOnce(&[String]) -> bool,
        committed: impl FnOnce(),
        progress: impl FnMut(String),
    ) -> Result<Option<ExitGuard>, String>;
    fn broker(&self) -> Result<Value, String>;
    fn confirm(&self, tasks: &[String]) -> bool;
}

struct NativeExit;

impl ExitCoordinator for NativeExit {
    fn coordinate(
        &self,
        tasks: impl FnOnce() -> Result<Vec<String>, String>,
        confirm: impl FnOnce(&[String]) -> bool,
        committed: impl FnOnce(),
        progress: impl FnMut(String),
    ) -> Result<Option<ExitGuard>, String> {
        coordinate_progress(tasks, confirm, committed, progress)
    }

    fn broker(&self) -> Result<Value, String> {
        crate::xberg_runtime::tray_background_control(false).and_then(crate::xberg_runtime::checked)
    }

    fn confirm(&self, tasks: &[String]) -> bool {
        confirm_app_exit(tasks)
    }
}

struct ExitRequest {
    local: LocalWork,
    events: mpsc::Sender<Command>,
}

impl ExitRequest {
    fn coordinate(self, coordinator: &impl ExitCoordinator) {
        let operation_id = crate::logging::new_operation_id();
        let _entered =
            crate::logging::operation_span_with_id("background", "tray_exit", &operation_id)
                .entered();
        tracing::info!(event = "tray_exit_started", "托盘请求整应用退出");
        let Self { local, events } = self;
        let show_progress = std::cell::Cell::new(false);
        let outcome = coordinator.coordinate(
            || {
                let broker = coordinator
                    .broker()
                    .map_err(|error| format!("无法核实共享 Xberg 的任务：{error}"))?;
                let active = broker["active"]
                    .as_u64()
                    .ok_or("无法核实共享 Xberg 的任务：后台状态不完整")?;
                let mut local = local.confirmation_tasks();
                if active > 0 {
                    local.push("共享 Xberg 推理".into());
                }
                Ok(local)
            },
            |tasks| {
                show_progress.set(true);
                coordinator.confirm(tasks)
            },
            || {
                // 退出提交已确认。先在线程安全边界取消本地复制，再停止其他服务。
                let (ready, received) = mpsc::sync_channel(1);
                if events
                    .send(Command::ExitWaiting(ready, show_progress.get()))
                    .is_ok()
                {
                    let _ = received.recv();
                }
            },
            |progress| {
                let _ = events.send(Command::ExitProgress(progress));
            },
        );
        match &outcome {
            Ok(Some(_)) => tracing::info!(
                event = "tray_exit_drain_pending",
                "任务和窗口已收尾；等待宿主和共享引擎终态"
            ),
            Ok(None) => tracing::info!(event = "tray_exit_cancelled"),
            Err(reason) => {
                tracing::warn!(event = "tray_exit_not_confirmed", reason = %crate::logging::safe_error(reason))
            }
        }
        let _ = events.send(Command::ExitCoordinated(outcome));
    }
}

/// 截图的可见阶段，不用窗口是否存在来判断任务是否结束。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CapturePhase {
    Idle,
    Selecting { copy: bool },
    WaitingModel,
    Recognizing,
    Copying,
}

impl CapturePhase {
    pub(super) fn busy(self) -> bool {
        self != Self::Idle
    }

    pub(super) fn protocol_state(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Selecting { copy: false } => "selecting",
            Self::Selecting { copy: true } => "selecting_copy",
            Self::WaitingModel => "waiting_model",
            Self::Recognizing => "recognizing",
            Self::Copying => "copying",
        }
    }

    fn busy_hint(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Selecting { .. } => Some("正在框选"),
            Self::WaitingModel => Some("等待模型就绪"),
            Self::Recognizing => Some("正在识别"),
            Self::Copying => Some("正在处理图片"),
        }
    }
}

#[derive(PartialEq, Eq)]
enum CaptureCancellation {
    NoActiveCapture,
    Request,
    AwaitPublishedCopy,
}

/// 同一会话宿主掌握的任务事实。共享推理及其他模块仍由既有协调器核实。
struct LocalWork {
    capture: CapturePhase,
    capture_cancellation: CaptureCancellation,
    model_loading: bool,
    copy_awaiting_receipt: bool,
    updates_active: bool,
}

impl LocalWork {
    fn idle(&self) -> bool {
        !self.capture.busy() && self.other_work_finished()
    }

    fn other_work_finished(&self) -> bool {
        !self.model_loading && !self.copy_awaiting_receipt && !self.updates_active
    }

    fn confirmation_tasks(&self) -> Vec<String> {
        let mut tasks = Vec::new();
        if let Some(label) = match self.capture {
            CapturePhase::Selecting { copy: true } => Some("图片复制框选"),
            CapturePhase::Selecting { copy: false } => Some("截图识别框选"),
            CapturePhase::WaitingModel | CapturePhase::Recognizing => Some("截图文字识别"),
            CapturePhase::Idle | CapturePhase::Copying => None,
        } {
            tasks.push(label.into());
        }
        if self.capture == CapturePhase::Copying || self.copy_awaiting_receipt {
            tasks.push("截图图片复制".into());
        }
        if self.model_loading {
            tasks.push("截图模型加载".into());
        }
        if self.updates_active {
            tasks.push("后台更新检查、下载或启动安装器".into());
        }
        tasks
    }
}

impl Service {
    pub(super) fn intake_paused(&self) -> bool {
        self.exit_preparing
            || self.exit_pending.is_some()
            || jchtools_foundation::app_exit::paused()
    }

    pub(super) fn require_intake(&self) -> Result<(), String> {
        if self.intake_paused() {
            Err("秒启工具箱正在处理退出请求，暂不接受新任务".into())
        } else {
            Ok(())
        }
    }

    pub(super) fn screenshot_phase(&self) -> CapturePhase {
        match self.phase {
            ActivityPhase::Idle => CapturePhase::Idle,
            ActivityPhase::Selecting => CapturePhase::Selecting {
                copy: self.copy_task.is_some(),
            },
            ActivityPhase::Processing if self.pending_image.is_some() => CapturePhase::WaitingModel,
            ActivityPhase::Processing => CapturePhase::Recognizing,
            ActivityPhase::Copying => CapturePhase::Copying,
        }
    }

    pub(super) fn publish_capture_busy_hint(&self) {
        self.tray
            .publish_busy_hint(self.screenshot_phase().busy_hint());
    }

    fn local_work(&self, updates_active: bool) -> LocalWork {
        let capture = self.screenshot_phase();
        let capture_cancellation = if !capture.busy() {
            CaptureCancellation::NoActiveCapture
        } else if self.copy_task.as_ref().is_some_and(|task| {
            // 发布锁正在被使用时不阻塞观察；实际取消仍会在同一把锁下复核。
            match task.state.try_lock() {
                Ok(state) => *state == CopyState::Published,
                Err(TryLockError::Poisoned(error)) => **error.get_ref() == CopyState::Published,
                Err(TryLockError::WouldBlock) => false,
            }
        }) {
            CaptureCancellation::AwaitPublishedCopy
        } else {
            CaptureCancellation::Request
        };
        LocalWork {
            capture,
            capture_cancellation,
            model_loading: self.model == ModelState::Loading,
            // 已取消或已发布都不是线程终态；收到相同代次的回执才从集合移除。
            copy_awaiting_receipt: !self.copy_jobs.is_empty(),
            updates_active,
        }
    }

    fn observe_local_work(&self) -> LocalWork {
        self.local_work(self.updates.as_ref().is_some_and(Updates::active))
    }

    pub(super) fn save_autostart(&mut self, enabled: bool) -> Result<(), String> {
        let result = self.save_autostart_with(enabled, autostart_value, set_autostart);
        self.refresh_settings();
        result
    }

    fn save_autostart_with(
        &self,
        enabled: bool,
        current: impl FnOnce() -> Result<AutostartValue, String>,
        save: impl FnOnce(bool) -> Result<(), String>,
    ) -> Result<(), String> {
        self.require_intake()?;
        if autostart_update_required(current()?, enabled) {
            save(enabled).inspect_err(|_| {
                tracing::error!(
                    component = "snap_ocr_service",
                    event = "ocr_settings_save_failed",
                    stage = "autostart",
                    "开机启动设置更新失败"
                );
            })
        } else {
            Ok(())
        }
    }

    pub(super) fn request_exit(&mut self) {
        self.request_exit_using(Self::open_settings, Self::show_local_settings, |request| {
            spawn_service_job("jchtools-app-exit", move || request.coordinate(&NativeExit))
        });
    }

    fn request_exit_using(
        &mut self,
        open_settings: impl FnOnce(&mut Self),
        show_error: impl FnOnce(&mut Self),
        launch: impl FnOnce(ExitRequest) -> io::Result<()>,
    ) {
        if self.exit_preparing {
            if self.exit_pending.is_some() {
                open_settings(self);
                self.expand_exit_detail();
            }
            return;
        }
        if self.exit_for_update && !self.stop_retry_needed {
            return;
        }
        if self.exit_pending.is_some() {
            if std::mem::take(&mut self.stop_retry_needed) {
                self.exit_error = None;
                self.stop_worker();
            }
            open_settings(self);
            self.expand_exit_detail();
            return;
        }
        self.exit_preparing = true;
        self.exit_error = None;
        self.exit_progress = None;
        let _ = self.work.send(Work::PauseKeepalive);
        // 在更新锁内暂停并核实在途工作，避免时钟在确认前漏进一轮更新。
        let local = self.local_work(self.updates.as_ref().is_some_and(Updates::pause));
        let request = ExitRequest {
            local,
            events: self.commands.clone(),
        };
        if let Err(error) = launch(request) {
            self.finish_app_exit_with(Err(format!("无法启动退出协调：{error}")), show_error);
        }
    }

    fn acknowledge_exit_wait(
        &mut self,
        ready: &mpsc::SyncSender<()>,
        show_progress: bool,
        show: impl FnOnce(&mut Self),
    ) {
        self.exit_pending = Some(Instant::now());
        if self.observe_local_work().capture_cancellation == CaptureCancellation::Request {
            self.cancel_recognition();
        }
        if let Some(updates) = &self.updates {
            updates.cancel_active();
        }
        if show_progress {
            show(self);
            self.expand_exit_detail();
        }
        let _ = ready.send(());
    }

    fn finish_app_exit_preparation(&mut self, result: Result<Option<ExitGuard>, String>) {
        self.finish_app_exit_with(result, Self::show_local_settings);
    }

    fn finish_app_exit_with(
        &mut self,
        result: Result<Option<ExitGuard>, String>,
        show_error: impl FnOnce(&mut Self),
    ) {
        self.exit_preparing = false;
        match result {
            Ok(Some(guard)) => {
                self.exit_guard = Some(guard);
                self.exit_progress =
                    Some("其他窗口和模块已结束；正在等待截图和共享推理安全停止。".into());
                self.stop_updates();
            }
            outcome => {
                self.exit_pending = None;
                self.exit_progress = None;
                if !jchtools_foundation::app_exit::paused() {
                    let _ = self.work.send(Work::ResumeKeepalive);
                    if let Some(updates) = &self.updates {
                        updates.resume();
                    }
                }
                if let Err(error) = outcome {
                    self.show_exit_error_with(error, show_error);
                }
            }
        }
    }

    fn show_exit_error_with(
        &mut self,
        error: impl std::fmt::Display,
        show: impl FnOnce(&mut Self),
    ) {
        tracing::warn!(event = "app_exit_failed", "秒启工具箱未完全退出");
        self.exit_error = Some(format!("退出未完成：{error}\n请从托盘选择「退出」重试。"));
        show(self);
        self.refresh_settings();
        self.expand_exit_detail();
    }

    fn expand_exit_detail(&self) {
        if let Some(window) = self.settings_window.as_ref() {
            window.set_status_detail_open(true);
        }
    }

    fn begin_stop(&mut self) {
        self.stop_updates();
        let local = self.observe_local_work();
        tracing::info!(
            event = "ocr_service_stopping",
            busy = local.capture.busy(),
            model_state = self.model.as_str(),
            "截图后台开始安全停止"
        );
        self.exit_pending = Some(Instant::now());
        if local.capture.busy() || local.model_loading {
            self.tray
                .notice("正在等待当前任务安全结束；退出完成前后台仍保持响应");
            self.open_settings();
        }
    }
    pub(super) fn stop_updates(&self) {
        if let Some(updates) = &self.updates {
            updates.stop();
        }
    }

    pub(super) fn can_force_exit(&self) -> bool {
        self.force_exit_ready(self.exit_guard.is_some(), |at| at.elapsed())
    }

    fn force_exit_ready(
        &self,
        guard_acquired: bool,
        elapsed: impl FnOnce(Instant) -> Duration,
    ) -> bool {
        if self.exit_for_update || !guard_acquired || self.force_exit_in_progress {
            return false;
        }
        let local = self.observe_local_work();
        local.capture == CapturePhase::Recognizing
            && local.other_work_finished()
            && self
                .exit_pending
                .is_some_and(|at| elapsed(at) >= Duration::from_secs(10))
    }

    fn check_update_idle(&self) -> Result<(), String> {
        if self.intake_paused() {
            return Err("截图后台正在处理退出请求，请稍后重试".into());
        }
        if !self.observe_local_work().idle() {
            return Err("截图后台或工具箱仍有任务，请在任务结束后重试安装".into());
        }
        Ok(())
    }

    fn request_maintenance_handoff(&mut self, path: std::path::PathBuf, response: ExitReply) {
        self.request_maintenance_using(response, |commands, reply| {
            spawn_service_job("jchtools-maintenance-handoff", move || {
                use jchtools_foundation::app_exit::maintenance::HostStop;
                let result = HostStop::verify(&path).and_then(|handoff| {
                    handoff.stop(
                        super::modules::recovery_plan,
                        crate::xberg_runtime::stop_idle_for_maintenance,
                    )
                });
                let _ = commands.send(Command::MaintenanceStopped(result, reply));
            })
        });
    }

    fn request_maintenance_using(
        &mut self,
        response: ExitReply,
        launch: impl FnOnce(mpsc::Sender<Command>, ExitReply) -> io::Result<()>,
    ) {
        let prepare = self
            .check_update_idle()
            .and_then(|()| self.prepare_update_shutdown());
        if let Err(error) = prepare {
            let _ = response.send(Err(error));
            return;
        }
        if let Err(error) = launch(self.commands.clone(), response.clone()) {
            self.finish_maintenance_handoff(Err(format!("无法准备维护：{error}")), response);
        }
    }

    fn prepare_update_shutdown(&mut self) -> Result<(), String> {
        // 在代理验证及停止期间阻止新截图，不提前取消在途业务或停止本服务。
        // 更新时钟在另一个线程，暂停接单时必须在锁内复核观察后的竞态。
        if let Some(updates) = &self.updates {
            if updates.pause() {
                updates.resume();
                return Err("后台更新仍有任务，请在任务结束后重试安装".into());
            }
        }
        self.exit_for_update = true;
        let _ = self.work.send(Work::PauseKeepalive);
        self.exit_pending = Some(Instant::now());
        self.exit_stop_sent = true;
        Ok(())
    }

    fn finish_maintenance_handoff(
        &mut self,
        result: Result<ExitGuard, String>,
        response: ExitReply,
    ) {
        self.exit_stop_sent = false;
        let result = match result {
            Ok(guard) => {
                self.exit_guard = Some(guard);
                self.begin_stop();
                Ok(())
            }
            Err(reason) => {
                self.exit_pending = None;
                self.exit_for_update = false;
                if !jchtools_foundation::app_exit::paused() {
                    let _ = self.work.send(Work::ResumeKeepalive);
                    if let Some(updates) = &self.updates {
                        updates.resume();
                    }
                }
                Err(reason)
            }
        };
        let _ = response.send(result);
    }

    pub(super) fn stop_worker(&mut self) {
        self.stop_worker_with_clock(Instant::now);
    }

    fn stop_worker_with_clock(&mut self, now: impl FnOnce() -> Instant) {
        self.stop_worker_using(
            now,
            Self::complete_exit,
            Self::show_local_settings,
            |commands| {
                spawn_service_job("jchtools-shared-engine-stop", move || {
                    finish_worker_stop(&commands);
                })
            },
        );
    }

    fn stop_worker_using(
        &mut self,
        now: impl FnOnce() -> Instant,
        complete_exit: impl FnOnce(&mut Self),
        show_error: impl FnOnce(&mut Self),
        stop_shared: impl FnOnce(mpsc::Sender<Command>) -> io::Result<()>,
    ) {
        if self.exit_pending.is_none()
            || self.exit_preparing
            || self.force_exit_in_progress
            || self.exit_stop_sent
            || self.stop_retry_needed
            || !self.observe_local_work().idle()
        {
            return;
        }
        if self.exit_for_update
            && self
                .exit_pending
                .is_some_and(|at| now().saturating_duration_since(at) < Duration::from_secs(2))
        {
            return;
        }
        self.exit_stop_sent = true;
        let stop = if self.exit_for_update {
            Work::StopAfterUpdateHandoff
        } else {
            Work::Stop
        };
        if self.work.send(stop).is_err() {
            if self.exit_for_update {
                complete_exit(self);
            } else if let Err(error) = stop_shared(self.commands.clone()) {
                // 推理线程意外退出并不意味着共享代理已退出。
                self.stop_failed_with(format!("无法启动共享 Xberg 停止请求：{error}"), show_error);
            }
        }
    }
    fn worker_stop_failed(&mut self, error: String, show_error: impl FnOnce(&mut Self)) {
        tracing::warn!(
            event = "ocr_stop_retry_scheduled",
            error_type = "stop_failed",
            "截图推理线程停止未完成，保留重试入口"
        );
        self.stop_failed_with(format!("共享 Xberg 尚未停止：{error}"), show_error);
    }

    fn stop_failed_with(&mut self, error: String, show_error: impl FnOnce(&mut Self)) {
        self.exit_stop_sent = false;
        self.stop_retry_needed = true;
        self.show_exit_error_with(error, show_error);
    }

    pub(super) fn complete_exit(&mut self) {
        self.complete_exit_with(
            super::tray::TrayHandle::stop,
            || {
                let _ = slint::quit_event_loop();
            },
            Self::show_local_settings,
        );
    }

    fn complete_exit_with(
        &mut self,
        stop_tray: impl FnOnce(&super::tray::TrayHandle) -> Result<(), String>,
        quit: impl FnOnce(),
        show_error: impl FnOnce(&mut Self),
    ) {
        if let Err(error) = stop_tray(&self.tray) {
            self.stop_failed_with(error, show_error);
            return;
        }
        self.stop_updates();
        // 异常停止也收尾观测，不能留下没有终态的在途任务。
        if self.diagnostic_task.is_some() {
            self.finish_task("cancelled", "service_exit");
        }
        tracing::info!(
            event = "ocr_service_exit_requested",
            "请求结束截图服务事件循环"
        );
        if let Some(result) = self.result.take() {
            result.hide_and_clear();
        }
        self.hide_progress();
        quit();
    }
    pub(super) fn pipe(&mut self, request: &Value) -> Value {
        self.pipe_with_autostart(request, None)
    }

    /// 管道分派（自启取值可注入）：autostart 为 None 时仅在成功响应
    /// 组装状态时才读取真实自启值，错误路径不触碰注册表。
    pub(super) fn pipe_with_autostart(
        &mut self,
        request: &Value,
        autostart: Option<&Result<AutostartValue, String>>,
    ) -> Value {
        let action = request.get("command").and_then(Value::as_str).unwrap_or("");
        let started = Instant::now();
        let command_kind = protocol::diagnostic_command(Some(action));
        tracing::debug!(
            event = "ocr_control_handler_started",
            command = command_kind,
            "截图服务开始处理控制命令"
        );
        let mut update_operation = None;
        let outcome = match action {
            "ping" | "get-state" => Ok(()),
            "open-settings" => {
                self.open_settings();
                Ok(())
            }
            "save-settings" => request
                .get("hotkey")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少有效快捷键".to_owned())
                .and_then(|hotkey| self.save_settings(hotkey)),
            "save-autostart" => request
                .get("autostart")
                .and_then(Value::as_bool)
                .ok_or_else(|| "缺少有效登录启动开关".to_owned())
                .and_then(|enabled| self.save_autostart(enabled)),
            "save-copy-settings" => match (
                request.get("copy_hotkey").and_then(Value::as_str),
                request
                    .get("max_image_bytes")
                    .and_then(Value::as_u64)
                    .and_then(|size| usize::try_from(size).ok())
                    .filter(|size| *size > 0),
            ) {
                (Some(hotkey), Some(max_bytes)) => self.save_copy_settings(hotkey, max_bytes),
                _ => Err("图片复制快捷键不能为空，最大图片大小必须是可表示的正整数字节数".into()),
            },
            "attach-main-exe" => request
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少主程序路径".to_string())
                .and_then(|path| self.attach_main_exe(path)),
            "retry-load" => self.require_intake().map(|()| self.retry()),
            "capture" => self.request_screenshot(false),
            "copy-capture" => self.request_screenshot(true),
            "cancel" => {
                self.cancel_recognition();
                Ok(())
            }
            "shutdown" => {
                self.request_exit();
                Ok(())
            }
            "check-updates" => self
                .updates
                .as_ref()
                .ok_or_else(|| "当前构建未启用正式版后台更新".to_owned())
                .and_then(super::update::Updates::check_now)
                .map(|id| update_operation = Some(id)),
            _ => Err("未知的截图服务命令".into()),
        };
        self.refresh_settings();
        match outcome {
            Ok(()) => {
                tracing::debug!(
                    event = "ocr_control_handler_completed",
                    command = command_kind,
                    model_state = self.model.as_str(),
                    busy = self.phase != ActivityPhase::Idle,
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图服务控制命令完成"
                );
                let mut status = match autostart {
                    Some(autostart) => self.status_with_autostart(autostart),
                    None => self.status(),
                };
                if let Some(id) = update_operation {
                    status["update_operation_id"] = Value::String(id);
                }
                status
            }
            Err(reason) => {
                tracing::warn!(
                    event = "ocr_control_handler_failed",
                    command = command_kind,
                    stage = command_kind,
                    error_type = "command",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图服务控制命令失败"
                );
                json!({"ok":false,"error":reason})
            }
        }
    }
    pub(super) fn handle(&mut self, command: Command) {
        match command {
            Command::Pipe(request, response, span) => {
                let _entered = span.enter();
                let _ = response.send(self.pipe(&request));
            }
            Command::MaintenanceHandoff(path, response) => {
                self.request_maintenance_handoff(path, response)
            }
            Command::MaintenanceStopped(result, response) => {
                self.finish_maintenance_handoff(result, response)
            }
            Command::CaptureRequested | Command::CopyCaptureRequested => {
                let copy = matches!(command, Command::CopyCaptureRequested);
                if let Err(error) = self.request_screenshot(copy) {
                    self.tray.notice(error);
                }
            }
            Command::Image(image, work) => {
                // 托盘销毁后可能仍有框选的迟到回执，不能重新启动已终结的任务。
                // 该提前 return 会跳过 handle 尾部公共收尾，守卫保留在分派处。
                if self.phase == ActivityPhase::Idle {
                    return;
                }
                self.handle_image(image, work);
            }
            Command::CancelledSelection => {
                self.end_task("cancelled", "selection");
                self.tray.notice("已取消截图");
            }
            Command::CaptureFailed(reason) => {
                self.end_task("failed", "capture");
                self.tray.notice(reason);
            }
            Command::ModelLoaded(outcome) => self.handle_model_loaded(outcome),
            Command::OcrFinished(outcome, work) => {
                if self.handle_ocr_finished(outcome, work) {
                    return;
                }
            }
            Command::CopyFinished(generation, outcome) => {
                self.handle_copy_finished(generation, outcome)
            }
            Command::TrayStopped => self.handle_tray_stopped(),
            Command::HotkeyUnavailable(reason) => {
                self.settings.warning = Some(reason);
                tracing::warn!(
                    event = "ocr_hotkey_warning",
                    error_type = "unavailable",
                    "截图热键不可用"
                );
            }
            Command::OpenMain => self.open_main(false),
            Command::OpenSettings => self.open_settings(),
            Command::InitializeAssets => self.open_main(true),
            Command::RetryModel => self.retry(),
            Command::CancelRecognition => {
                self.cancel_recognition();
            }
            Command::CloseSettings => {
                if let Some(window) = self.settings_window.as_ref() {
                    window.set_draft_key("".into());
                    window.set_autostart_draft(window.get_autostart_enabled());
                    let _ = window.hide();
                }
            }
            Command::ForceExitRequested => self.handle_force_exit_requested(),
            Command::ForceExitFinished(result) => {
                self.finish_force_exit(result, Self::show_local_settings);
            }
            Command::ToggleAutostart => self.handle_toggle_autostart(),
            Command::HotkeyReplaced(outcome) => self.finish_hotkey_receipt(Some(outcome)),
            Command::HotkeyReceiptTimedOut => self.finish_hotkey_receipt(None),
            Command::CopyHotkeyReplaced(outcome) => self.finish_copy_hotkey_receipt(Some(outcome)),
            Command::CopyHotkeyReceiptTimedOut => self.finish_copy_hotkey_receipt(None),
            Command::ExitRequested => self.request_exit(),
            Command::ExitWaiting(ready, show_progress) => {
                self.acknowledge_exit_wait(&ready, show_progress, Self::show_local_settings);
            }
            Command::ExitProgress(progress) => {
                self.exit_progress = Some(progress);
            }
            Command::ExitCoordinated(result) => self.finish_app_exit_preparation(result),
            Command::WorkerStopped(span) => {
                let _entered = span.enter();
                tracing::debug!(event = "ocr_stop_received", "已收到截图推理线程停止回执");
                self.complete_exit();
                return;
            }
            Command::WorkerStopFailed(span, error) => {
                let _entered = span.enter();
                self.worker_stop_failed(error, Self::show_local_settings);
            }
        }
        self.stop_worker();
        self.refresh_settings();
    }

    fn handle_tray_stopped(&mut self) {
        if self.exit_pending.is_none() && !self.exit_for_update {
            super::runtime::publish_tray_failure();
        }
        self.settings.warning = Some("托盘服务已退出，截图暂不可用".into());
        if matches!(self.screenshot_phase(), CapturePhase::Selecting { .. }) {
            self.end_task("failed", "capture");
            self.tray.notice("托盘服务已退出，截图未完成");
        }
    }
    /// Command::ForceExitRequested 分支：退出等待超时后的强制停止入口。
    fn handle_force_exit_requested(&mut self) {
        let ready = self.can_force_exit();
        self.request_force_exit(ready, Self::show_local_settings, |commands| {
            spawn_service_job("jchtools-screenshot-force-exit", move || {
                finish_force_stop(&commands, crate::xberg_runtime::tray_force_background_exit);
            })
        });
    }

    fn request_force_exit(
        &mut self,
        ready: bool,
        show_error: impl FnOnce(&mut Self),
        launch: impl FnOnce(mpsc::Sender<Command>) -> io::Result<()>,
    ) {
        if !ready {
            return;
        }
        // exit_guard 证明其他服务已退出；代理仍须拒绝有其他在途推理的强制请求。
        self.force_exit_in_progress = true;
        if let Err(error) = launch(self.commands.clone()) {
            self.force_exit_in_progress = false;
            self.show_exit_error_with(format!("无法发出截图推理强制退出请求：{error}"), show_error);
        }
    }
    fn finish_force_exit(
        &mut self,
        result: Result<(), String>,
        show_error: impl FnOnce(&mut Self),
    ) {
        self.force_exit_in_progress = false;
        if let Err(error) = result {
            self.show_exit_error_with(error, show_error);
        }
    }

    /// Command::ToggleAutostart 分支：独立切换登录启动。
    fn handle_toggle_autostart(&self) {
        self.toggle_autostart_with(autostart_value, set_autostart);
    }

    fn toggle_autostart_with(
        &self,
        current: impl FnOnce() -> Result<AutostartValue, String>,
        save: impl FnOnce(bool) -> Result<(), String>,
    ) {
        if self.intake_paused() {
            return;
        }
        let started = Instant::now();
        tracing::info!(
            component = "snap_ocr_service",
            event = "ocr_autostart_toggle_started",
            "请求切换截图服务开机启动"
        );
        if let Err(reason) = current().and_then(|state| save(state != AutostartValue::Current)) {
            tracing::error!(
                component = "snap_ocr_service",
                event = "ocr_autostart_toggle_failed",
                stage = "autostart_update",
                error_type = "update_failed",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图开机启动设置更新失败"
            );
            self.tray.notice(reason);
        } else {
            tracing::info!(
                component = "snap_ocr_service",
                event = "ocr_autostart_toggle_completed",
                result = "updated",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图开机启动设置已更新"
            );
        }
    }
}

fn finish_force_stop(
    commands: &mpsc::Sender<Command>,
    control: impl FnOnce() -> Result<Value, String>,
) {
    let started = Instant::now();
    tracing::warn!(event = "ocr_force_stop_started", "开始强制停止共享后台");
    let result = control()
        .and_then(crate::xberg_runtime::checked)
        .map(|_| ());
    if result.is_ok() {
        tracing::info!(
            event = "ocr_force_stop_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "共享后台强制停止完成"
        );
    } else {
        tracing::error!(
            event = "ocr_force_stop_failed",
            error_type = "runtime",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "共享后台强制停止失败"
        );
    }
    let _ = commands.send(Command::ForceExitFinished(result));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::super::update::ClockEvent;
    use super::super::{service_fixture, OcrError, PendingCopyHotkey, Settings};
    use super::*;
    use crate::capture_win::BgrImage;
    use crate::result_window::ResultWindowHandle;
    use std::fs;
    use std::sync::atomic::Ordering;

    const MONITOR: (i32, i32, i32, i32) = (-960, 30, 800, 500);

    fn pixel() -> BgrImage {
        BgrImage::from_vec(1, 1, vec![7, 35, 152]).unwrap()
    }

    struct ExitAssessment {
        broker_status: Result<Value, String>,
        prompt: std::cell::RefCell<Vec<String>>,
    }

    impl ExitCoordinator for ExitAssessment {
        fn coordinate(
            &self,
            tasks: impl FnOnce() -> Result<Vec<String>, String>,
            confirm: impl FnOnce(&[String]) -> bool,
            _committed: impl FnOnce(),
            _progress: impl FnMut(String),
        ) -> Result<Option<ExitGuard>, String> {
            let tasks = tasks()?;
            assert!(!tasks.is_empty(), "预检不得漏掉在途任务");
            assert!(!confirm(&tasks), "测试中的退出预检应被拒绝");
            Ok(None)
        }

        fn broker(&self) -> Result<Value, String> {
            self.broker_status.clone()
        }

        fn confirm(&self, tasks: &[String]) -> bool {
            self.prompt.borrow_mut().extend_from_slice(tasks);
            false
        }
    }

    #[test]
    fn exiting_with_inflight_ocr_lists_local_and_shared_work_and_declining_resumes_without_cancel(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.phase = ActivityPhase::Processing;
        service.model = ModelState::Ready;
        let assessment = ExitAssessment {
            broker_status: Ok(json!({"active":1})),
            prompt: std::cell::RefCell::default(),
        };
        service.request_exit_using(
            |_| panic!("尚未退出，不应展示收尾界面"),
            |_| panic!("用户拒绝不是异常"),
            |request| {
                request.coordinate(&assessment);
                Ok(())
            },
        );
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert_eq!(
            assessment.prompt.into_inner(),
            ["截图文字识别", "共享 Xberg 推理"]
        );
        assert!(service.intake_paused());
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle(events.try_recv().unwrap());
        assert!(!service.intake_paused());
        assert!(!service.cancel.load(Ordering::Acquire));
        assert_eq!(service.phase, ActivityPhase::Processing);
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        Ok(())
    }

    #[test]
    fn unknown_tray_broker_state_fails_before_confirmation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (broker_status, expected) in [
            (Ok(json!({"active":null})), "后台状态不完整"),
            (
                Err("连接已关闭".into()),
                "无法核实共享 Xberg 的任务：连接已关闭",
            ),
        ] {
            let (mut service, work, events) = service_fixture(dir.path());
            service.model = ModelState::Ready;
            let assessment = ExitAssessment {
                broker_status,
                prompt: std::cell::RefCell::default(),
            };
            service.request_exit_using(
                |_| panic!("未知状态不展开收尾界面"),
                |_| panic!("调度成功"),
                |request| {
                    request.coordinate(&assessment);
                    Ok(())
                },
            );
            assert!(assessment.prompt.into_inner().is_empty());
            assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
            let Command::ExitCoordinated(outcome) = events.try_recv().unwrap() else {
                panic!("未返回终态");
            };
            assert!(outcome.as_ref().unwrap_err().contains(expected));
            service.finish_app_exit_with(outcome, |_| {});
            assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
            assert!(!service.intake_paused());
        }
        Ok(())
    }

    #[test]
    fn failed_exit_thread_restores_admission_and_reports_retry_hint() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.request_exit_using(
            |_| panic!("未开始关闭"),
            |service| {
                assert!(service
                    .exit_error
                    .as_deref()
                    .unwrap()
                    .contains("退出未完成"))
            },
            |_| Err(io::Error::other("不能创建线程")),
        );
        assert!(!service.intake_paused());
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        let error = service.exit_error.unwrap();
        assert!(error.contains("不能创建线程"));
        assert!(error.contains("从托盘选择「退出」重试"));
        Ok(())
    }

    #[test]
    fn worker_stop_failure_preserves_reason_and_waits_for_explicit_retry() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.exit_pending = Some(Instant::now());
        service.exit_stop_sent = true;
        let mut notice = None;
        service.worker_stop_failed("代理不可用".into(), |state| {
            notice = state.exit_error.clone()
        });
        assert!(notice.unwrap().contains("共享 Xberg 尚未停止：代理不可用"));
        assert!(service.stop_retry_needed && !service.exit_stop_sent);
        service.stop_worker();
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.request_exit_using(|_| {}, |_| panic!("已可重试"), |_| panic!("无需重新协调"));
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        assert!(service.exit_error.is_none());
        Ok(())
    }

    #[test]
    fn unconfirmed_tray_cleanup_keeps_loop_open_and_retries_stop_before_quitting() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.exit_pending = Some(Instant::now());
        service.exit_stop_sent = true;
        service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
        let result = ResultWindowHandle::in_memory("旧结果", MONITOR).unwrap();
        let window = result.as_weak().upgrade().unwrap();
        service.result = Some(result);
        service.complete_exit_with(
            |_| Err("通知区图标仍在".into()),
            || panic!("未确认清理不能退出"),
            |service| {
                assert!(service
                    .exit_error
                    .as_deref()
                    .unwrap()
                    .contains("通知区图标仍在"))
            },
        );
        assert!(service.diagnostic_task.is_some(), "清理失败不是任务终态");
        assert!(window.window().is_visible());
        assert_eq!(window.get_ocr_text().as_str(), "旧结果");
        service.stop_worker();
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.request_exit_using(
            |_| {},
            |_| panic!("重试不报失败"),
            |_| panic!("已有退出请求，不能启动新协调"),
        );
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        let mut quit = false;
        let ((), events) = crate::service::record_test_logs(|| {
            service.complete_exit_with(|_| Ok(()), || quit = true, |_| panic!("清理成功"));
        });
        assert!(quit);
        assert!(service.diagnostic_task.is_none());
        assert!(service.result.is_none());
        assert!(!window.window().is_visible());
        assert!(window.get_ocr_text().is_empty());
        assert!(events.iter().any(|event| {
            event
                .get("stage")
                .is_some_and(|stage| stage == "service_exit")
                && event
                    .get("result")
                    .is_some_and(|result| result == "cancelled")
        }));
        assert!(service.exit_error.is_none());
        Ok(())
    }

    #[test]
    fn maintenance_dispatch_failure_restores_admission_and_keeps_business_running() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (send, response) = mpsc::sync_channel(1);
        service.request_maintenance_using(send, |_, _| Err(io::Error::other("预检线程故障")));
        assert!(response
            .try_recv()
            .unwrap()
            .unwrap_err()
            .contains("预检线程故障"));
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.intake_paused());
        assert!(!service.cancel.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn force_dispatch_failure_allows_retry_and_ack_does_not_complete_active_ocr() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.phase = ActivityPhase::Processing;
        service.exit_pending = Some(Instant::now());
        service.handle(Command::ForceExitRequested);
        assert!(!service.force_exit_in_progress);
        let allowed = service.force_exit_ready(true, |_| Duration::from_secs(10));
        service.request_force_exit(allowed, |_| {}, |_| Err(io::Error::other("不能派发")));
        assert!(service.exit_error.as_deref().unwrap().contains("不能派发"));
        assert!(service.force_exit_ready(true, |_| Duration::from_secs(10)));
        service.request_force_exit(
            allowed,
            |_| panic!("代理答复由事件处理"),
            |commands| {
                finish_force_stop(&commands, || {
                    Ok(json!({
                        "ok":false,"error_kind":"busy","error":"共享文档任务尚未完成"
                    }))
                });
                Ok(())
            },
        );
        let Command::ForceExitFinished(result) = events.try_recv().unwrap() else {
            panic!("拒绝强制停止也必须收到回执");
        };
        service.finish_force_exit(result, |service| {
            assert!(service
                .exit_error
                .as_deref()
                .unwrap()
                .contains("共享文档任务尚未完成"));
        });
        assert!(service.force_exit_ready(true, |_| Duration::from_secs(10)));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));

        service.request_force_exit(
            allowed,
            |_| panic!("停止已派发"),
            |commands| {
                finish_force_stop(&commands, || Ok(json!({"ok":true})));
                Ok(())
            },
        );
        assert!(service.force_exit_in_progress);
        assert!(!service.force_exit_ready(true, |_| Duration::from_secs(10)));
        service.handle(events.try_recv().unwrap());
        assert_eq!(service.phase, ActivityPhase::Processing);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle(Command::OcrFinished(Err(OcrError::Cancelled), MONITOR));
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        Ok(())
    }

    #[test]
    fn lost_worker_requires_shared_engine_shutdown_except_after_update_handoff() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for update in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            drop(work);
            service.model = ModelState::Ready;
            let at = Instant::now();
            service.exit_pending = Some(at);
            service.exit_for_update = update;
            let mut quit = false;
            service.stop_worker_using(
                || at + Duration::from_secs(2),
                |_| quit = true,
                |service| {
                    assert!(service
                        .exit_error
                        .as_deref()
                        .unwrap()
                        .contains("共享 Xberg 停止请求"))
                },
                |_| {
                    assert!(!update, "升级已确认引擎完全退出，不能再次发出停止请求");
                    Err(io::Error::other("无法派发"))
                },
            );
            assert_eq!(quit, update);
            assert_eq!(service.stop_retry_needed, !update);
            assert_eq!(service.exit_stop_sent, update);
        }
        Ok(())
    }

    #[test]
    fn active_model_or_copy_blocks_preflight_even_when_no_selection_is_visible() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for copy in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            if copy {
                service.model = ModelState::Ready;
                service.copy_jobs.insert(17);
            }
            let (reply, response) = mpsc::sync_channel(1);
            service.handle(Command::MaintenanceHandoff(dir.path().to_owned(), reply));
            assert!(response
                .try_recv()
                .unwrap()
                .unwrap_err()
                .contains("仍有任务"));
            assert!(!service.intake_paused());
            assert!(!service.cancel.load(Ordering::Acquire));
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        Ok(())
    }

    #[test]
    fn accepted_exit_checks_broker_then_waits_until_copy_cancellation_before_stopping_peers(
    ) -> io::Result<()> {
        struct Coordinator;

        impl ExitCoordinator for Coordinator {
            fn coordinate(
                &self,
                tasks: impl FnOnce() -> Result<Vec<String>, String>,
                confirm: impl FnOnce(&[String]) -> bool,
                committed: impl FnOnce(),
                _progress: impl FnMut(String),
            ) -> Result<Option<ExitGuard>, String> {
                assert!(confirm(&tasks()?));
                committed();
                Err("其他后台收尾失败".into())
            }

            fn broker(&self) -> Result<Value, String> {
                Ok(json!({"active":0}))
            }

            fn confirm(&self, tasks: &[String]) -> bool {
                assert_eq!(tasks, ["截图图片复制"]);
                true
            }
        }

        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(true, || 4, |_, _| Ok(()))
            .unwrap();
        let generation = service.copy_task.as_ref().unwrap().generation;
        let copy = service.copy_task.as_ref().unwrap().state.clone();
        service.phase = ActivityPhase::Copying;
        service.copy_jobs.insert(generation);
        service.request_exit_using(
            |_| panic!("不重复启动"),
            |_| panic!("协调已派发"),
            |request| {
                spawn_service_job("jchtools-app-exit", move || {
                    request.coordinate(&Coordinator)
                })
            },
        );
        let Command::ExitWaiting(reply, show_progress) =
            events.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("未等待截图停止");
        };
        assert!(show_progress);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.acknowledge_exit_wait(&reply, show_progress, |service| {
            assert_eq!(*copy.lock().unwrap(), CopyState::Cancelled);
            assert!(service.intake_paused());
        });
        let Command::ExitCoordinated(outcome) =
            events.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("未收到退出协调终态");
        };
        service.finish_app_exit_with(outcome, |service| {
            assert!(service
                .exit_error
                .as_deref()
                .unwrap()
                .contains("其他后台收尾失败"));
        });
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.intake_paused());
        assert!(
            service.copy_jobs.contains(&generation),
            "取消不代替实际任务终态"
        );
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn exit_wait_ack_cancels_copy_before_acknowledging_other_modules() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(true, || 9, |_, _| Ok(()))
            .unwrap();
        let task = service.copy_task.as_ref().unwrap();
        let generation = task.generation;
        let state = task.state.clone();
        service.phase = ActivityPhase::Copying;
        service.copy_jobs.insert(generation);
        let (ready, ack) = mpsc::sync_channel(1);
        service.handle(Command::ExitWaiting(ready, false));
        ack.try_recv().unwrap();
        assert_eq!(*state.lock().unwrap(), CopyState::Cancelled);
        assert!(service.intake_paused());
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle(Command::CopyFinished(generation, Err("已取消".into())));
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        Ok(())
    }

    #[test]
    fn update_handoff_pauses_new_work_and_recovers_admission_after_failed_preflight(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (reply, response) = mpsc::sync_channel(1);
        service.request_maintenance_using(reply, |commands, reply| {
            commands
                .send(Command::MaintenanceStopped(
                    Err("共享模块仍有任务".into()),
                    reply,
                ))
                .unwrap();
            Ok(())
        });
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        for action in ["capture", "copy-capture", "retry-load"] {
            let rejected = service.pipe_with_autostart(
                &json!({"command":action}),
                Some(&Ok(AutostartValue::Absent)),
            );
            assert_eq!(rejected["ok"], false);
            assert!(rejected["error"].as_str().unwrap().contains("退出请求"));
        }
        assert!(matches!(
            response.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle(events.try_recv().unwrap());
        assert_eq!(response.try_recv().unwrap(), Err("共享模块仍有任务".into()));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.intake_paused());
        Ok(())
    }

    #[test]
    fn pending_shortcut_does_not_block_independent_autostart_toggle() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.pending_copy_hotkey = Some(PendingCopyHotkey {
            hotkey: "Ctrl+Shift+F9".into(),
            max_image_bytes: 512,
        });
        for (prior, next) in [
            (AutostartValue::Current, false),
            (AutostartValue::SystemDisabled, true),
        ] {
            let mut proposal = None;
            let (_, logs) = crate::service::record_test_logs(|| {
                service.toggle_autostart_with(
                    || Ok(prior),
                    |enabled| {
                        proposal = Some(enabled);
                        Ok(())
                    },
                );
            });
            assert_eq!(proposal, Some(next));
            assert!(service.pending_copy_hotkey.is_some());
            assert!(logs
                .iter()
                .any(|log| log.get("result").is_some_and(|v| v == "updated")));
        }
        for read_failed in [true, false] {
            let (_, logs) = crate::service::record_test_logs(|| {
                service.toggle_autostart_with(
                    || {
                        if read_failed {
                            Err("不可读".into())
                        } else {
                            Ok(AutostartValue::Current)
                        }
                    },
                    |enabled| {
                        assert!(!read_failed && !enabled);
                        Err("无法写入".into())
                    },
                );
            });
            assert!(logs
                .iter()
                .any(|log| log.get("stage").is_some_and(|v| v == "autostart_update")));
            assert!(!logs
                .iter()
                .any(|log| log.get("result").is_some_and(|v| v == "updated")));
        }
        Ok(())
    }

    #[test]
    fn force_exit_requires_guard_expired_wait_and_only_active_ocr() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.exit_pending = Some(Instant::now());
        service.phase = ActivityPhase::Processing;
        service.model = ModelState::Ready;
        assert!(!service.force_exit_ready(false, |_| Duration::from_secs(30)));
        assert!(!service.force_exit_ready(true, |_| Duration::from_millis(9999)));
        assert!(service.force_exit_ready(true, |_| Duration::from_secs(10)));
        service.pending_image = Some((pixel(), MONITOR));
        assert!(!service.force_exit_ready(true, |_| Duration::from_secs(30)));
        service.pending_image = None;
        service.copy_jobs.insert(1);
        assert!(!service.force_exit_ready(true, |_| Duration::from_secs(30)));
        service.copy_jobs.clear();
        service.model = ModelState::Loading;
        assert!(!service.force_exit_ready(true, |_| Duration::from_secs(30)));
        service.model = ModelState::Ready;
        service.exit_for_update = true;
        assert!(!service.force_exit_ready(true, |_| Duration::from_secs(30)));
        Ok(())
    }

    #[test]
    fn asset_initialization_only_uses_existing_launcher_when_intake_is_open() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.main_exe = Some(dir.path().join("已移动.exe"));
        let (_, logs) =
            crate::service::record_test_logs(|| service.handle(Command::InitializeAssets));
        assert!(logs
            .iter()
            .any(|log| log.get("stage").is_some_and(|v| v == "resolve_executable")));
        service.exit_preparing = true;
        let (_, logs) = crate::service::record_test_logs(|| {
            service.handle(Command::InitializeAssets);
            service.handle(Command::OpenMain);
            service.handle(Command::ToggleAutostart);
        });
        assert!(!logs
            .iter()
            .filter_map(|log| log.get("event"))
            .any(|name| name.starts_with("ocr_main_spawn")
                || name.starts_with("ocr_autostart_toggle")));
        Ok(())
    }

    #[test]
    fn busy_maintenance_and_closing_intake_do_not_interrupt_running_copy() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.phase = ActivityPhase::Copying;
        service.copy_jobs.insert(2);
        let (send, reply) = mpsc::sync_channel(1);
        service.handle(Command::MaintenanceHandoff(dir.path().to_owned(), send));
        assert!(reply.try_recv().unwrap().unwrap_err().contains("仍有任务"));
        assert_eq!(service.phase, ActivityPhase::Copying);
        assert!(!service.cancel.load(Ordering::Acquire));
        service.exit_preparing = true;
        let (maintenance, response) = mpsc::sync_channel(1);
        service.request_maintenance_using(maintenance, |_, _| panic!("不能启动第二次退出协调"));
        assert!(response
            .try_recv()
            .unwrap()
            .unwrap_err()
            .contains("退出请求"));
        let state = service.pipe_with_autostart(
            &json!({"command":"shutdown"}),
            Some(&Ok(AutostartValue::Absent)),
        );
        assert_eq!(state["ok"], true);
        assert_eq!(state["task"], "copying");
        service.handle(Command::ExitRequested);
        service.handle(Command::CopyCaptureRequested);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn maintenance_stop_stops_updates_and_marks_exit_wait_without_touching_idle_tasks(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        let (updates, clock) = Updates::new().unwrap();
        service.updates = Some(updates);
        service.model = ModelState::Ready;
        let ((), logs) = crate::service::record_test_logs(|| {
            service.begin_stop();
        });
        assert!(service.exit_pending.is_some());
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::Stop)));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let stopping = logs
            .iter()
            .find(|log| log.get("event").map(String::as_str) == Some("ocr_service_stopping"))
            .expect("开始安全停止必须记录任务状态");
        assert_eq!(stopping.get("busy").map(String::as_str), Some("false"));
        assert_eq!(
            stopping.get("model_state").map(String::as_str),
            Some("ready")
        );
        Ok(())
    }

    #[test]
    fn worker_stop_receipt_finishes_exit_diagnostics_without_restarting_worker() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.phase = ActivityPhase::Processing;
        service.exit_pending = Some(Instant::now());
        service.exit_stop_sent = true;
        service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
        let ((), logs) = crate::service::record_test_logs(|| {
            service.handle(Command::WorkerStopped(tracing::Span::none()));
        });
        assert!(service.diagnostic_task.is_none());
        assert!(service.exit_error.is_none());
        assert!(logs
            .iter()
            .any(|log| log.get("event").map(String::as_str) == Some("ocr_stop_received")));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("ocr_service_exit_requested")
        }));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("ocr_task_completed")
                && log.get("result").map(String::as_str) == Some("cancelled")
                && log.get("stage").map(String::as_str) == Some("service_exit")
        }));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn maintenance_handoff_verification_failure_restores_background_intake() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (reply, response) = mpsc::sync_channel(1);
        service.request_maintenance_handoff(dir.path().join("missing-handoff"), reply);
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(service.exit_for_update);
        assert!(service.exit_pending.is_some());
        assert!(service.exit_stop_sent);
        let command = events.recv().unwrap();
        let Command::MaintenanceStopped(result, reply_sender) = command else {
            panic!("维护交接线程必须回传验证终态");
        };
        assert_eq!(
            result.as_ref().err().map(String::as_str),
            Some("尚无维护凭据")
        );
        service.handle(Command::MaintenanceStopped(result, reply_sender));
        assert_eq!(response.try_recv().unwrap(), Err("尚无维护凭据".into()));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.exit_for_update);
        assert!(service.exit_pending.is_none());
        assert!(!service.exit_stop_sent);
        assert!(!service.intake_paused());
        Ok(())
    }

    #[test]
    fn failed_maintenance_dispatch_resumes_update_intake_without_losing_service() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (updates, clock) = Updates::new().unwrap();
        service.updates = Some(updates);
        let (send, response) = mpsc::sync_channel(1);
        service.request_maintenance_using(send, |_, _| Err(io::Error::other("维护线程不可用")));
        let error = response.try_recv().unwrap().unwrap_err();
        assert!(error.contains("无法准备维护：维护线程不可用"));
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::IntakeResumed)));
        assert!(!service.intake_paused());
        assert!(!service.exit_for_update);
        assert!(service.exit_pending.is_none());
        Ok(())
    }

    #[test]
    fn force_stop_reports_success_and_failure_outcomes_for_retry_ui() {
        let (commands, events) = mpsc::channel();
        let ((), logs) = crate::service::record_test_logs(|| {
            finish_force_stop(&commands, || Ok(json!({"ok":true})));
        });
        assert!(matches!(
            events.try_recv(),
            Ok(Command::ForceExitFinished(Ok(())))
        ));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("ocr_force_stop_completed")
        }));
        assert!(!logs
            .iter()
            .any(|log| { log.get("event").map(String::as_str) == Some("ocr_force_stop_failed") }));

        let ((), logs) = crate::service::record_test_logs(|| {
            finish_force_stop(&commands, || Err("引擎尚未响应".into()));
        });
        let Ok(Command::ForceExitFinished(Err(reason))) = events.try_recv() else {
            panic!("强制停止失败必须回传失败原因");
        };
        assert_eq!(reason, "引擎尚未响应");
        assert!(logs
            .iter()
            .any(|log| { log.get("event").map(String::as_str) == Some("ocr_force_stop_failed") }));
    }
    #[test]
    fn startup_can_be_disabled_without_accessing_damaged_screenshot_settings() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (service, _, _) = service_fixture(dir.path());
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{")?;
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let mut writes = Vec::new();
        service
            .save_autostart_with(
                false,
                || Ok(AutostartValue::Current),
                |enabled| {
                    writes.push(enabled);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(writes, [false]);
        assert_eq!(fs::read(path)?, b"{");
        Ok(())
    }

    /// O-14 / O-15：已保存的 OCR 热键未变化但当前未注册（启动时被其他
    /// 程序占用）时，保存开机启动不得被重试注册的冲突拖累成整单失败。
    #[test]
    fn unchanged_unregistered_ocr_hotkey_still_saves_autostart() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let saved_hotkey = service.settings.hotkey.clone();
        let mut writes = Vec::new();
        service
            .save_autostart_with(
                true,
                || Ok(AutostartValue::Absent),
                |enabled| {
                    writes.push(enabled);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(writes, [true]);
        assert_eq!(service.settings.hotkey, saved_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, saved_hotkey);
        assert!(service.pending_hotkey.is_none());
        Ok(())
    }

    #[test]
    fn startup_update_failure_leaves_shortcuts_and_disk_unchanged() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let old_hotkey = service.settings.hotkey.clone();
        let (result, events) = super::super::record_test_logs(|| {
            service.save_autostart_with(
                true,
                || Ok(AutostartValue::Absent),
                |_| Err("系统禁止自动启动".into()),
            )
        });
        assert_eq!(result, Err("系统禁止自动启动".into()));
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "ocr_settings_save_failed")
                && event.get("stage").is_some_and(|stage| stage == "autostart")
        }));
        assert_eq!(service.settings.hotkey, old_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, old_hotkey);
        Ok(())
    }

    #[test]
    fn tray_shutdown_aborts_selection_but_does_not_discard_inflight_recognition() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let autostart_value = Ok(AutostartValue::Absent);
        let autostart = Some(&autostart_value);
        for (phase, task) in [
            (ActivityPhase::Selecting, "idle"),
            (ActivityPhase::Processing, "recognizing"),
        ] {
            let (mut service, work, _) = service_fixture(dir.path());
            service.model = ModelState::Ready;
            service.phase = phase;
            let (_, logs) = crate::service::record_test_logs(|| {
                service.handle(Command::HotkeyUnavailable("热键被占用".into()));
            });
            assert!(logs
                .iter()
                .any(|log| log.get("event").is_some_and(|v| v == "ocr_hotkey_warning")));
            let unavailable =
                service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
            assert_eq!(unavailable["error"], "热键被占用");
            if phase == ActivityPhase::Selecting {
                assert_eq!(
                    service.observe_local_work().confirmation_tasks(),
                    ["截图识别框选"]
                );
            }
            service.handle(Command::TrayStopped);
            let state = service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
            assert_eq!(state["task"], task);
            assert!(state["error"].as_str().unwrap().contains("托盘服务已退出"));
            assert!(!service.cancel.load(Ordering::Acquire));
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        Ok(())
    }

    #[test]
    fn published_copy_and_earlier_cancelled_copy_both_hold_exit_until_receipt() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(true, || 7, |_, _| Ok(()))
            .unwrap();
        assert_eq!(
            service.observe_local_work().confirmation_tasks(),
            ["图片复制框选"]
        );
        let copy = service.copy_task.as_ref().unwrap();
        let generation = copy.generation;
        let published = std::sync::Arc::clone(&copy.state);
        *published.lock().unwrap() = CopyState::Published;
        service.phase = ActivityPhase::Copying;
        let older = generation.wrapping_sub(1);
        service.copy_jobs.extend([older, generation]);
        assert_eq!(
            service.observe_local_work().confirmation_tasks(),
            ["截图图片复制"]
        );

        let (ready, ack) = mpsc::sync_channel(1);
        service.handle(Command::ExitWaiting(ready, false));
        ack.try_recv().unwrap();
        assert_eq!(*published.lock().unwrap(), CopyState::Published);
        assert!(!service.cancel.load(Ordering::Acquire));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));

        service.handle(Command::CopyFinished(generation, Ok(512)));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle(Command::CopyFinished(older, Err("已取消".into())));
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        Ok(())
    }

    #[test]
    fn login_pipe_validates_input_and_rejects_changes_during_handoff() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        assert_eq!(
            service.pipe(&json!({"command":"save-autostart", "autostart":"yes"})),
            json!({"ok":false, "error":"缺少有效登录启动开关"})
        );
        service.exit_preparing = true;
        let reply = service.pipe(&json!({"command":"save-autostart", "autostart":true}));
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().contains("退出请求"));
        Ok(())
    }
}
