//! `Service` 的截图任务、退出流程与控制管道命令分派。

use std::io;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jchtools_foundation::app_exit::{coordinate_checked, ExitGuard};
use serde_json::{json, Value};
use slint::ComponentHandle;

use super::autostart::{autostart_value, set_autostart, AutostartValue};
use super::clipboard::{copy_text, gui_process_alive};
use super::inference::finish_worker_stop;
use super::protocol;
use super::windows_ui::confirm_app_exit;
use super::{
    ActivityPhase, Command, CopyState, CopyTask, LoadFailure, ModelState, OcrError, Service, Work,
};
use crate::capture_win::BgrImage;
use crate::result_window::ResultWindowHandle;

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
    ) -> Result<Option<ExitGuard>, String> {
        coordinate_checked(tasks, confirm, committed)
    }

    fn broker(&self) -> Result<Value, String> {
        crate::xberg_runtime::tray_background_control(false).and_then(crate::xberg_runtime::checked)
    }

    fn confirm(&self, tasks: &[String]) -> bool {
        confirm_app_exit(tasks)
    }
}

struct ExitRequest {
    local: Vec<String>,
    events: mpsc::Sender<Command>,
    maintenance: Option<ExitReply>,
}

impl ExitRequest {
    fn coordinate(self, coordinator: &impl ExitCoordinator) {
        let Self {
            mut local,
            events,
            maintenance,
        } = self;
        let show_progress = std::cell::Cell::new(false);
        let outcome = coordinator.coordinate(
            || {
                let broker = coordinator
                    .broker()
                    .map_err(|error| format!("无法核实共享 Xberg 的任务：{error}"))?;
                let active = broker["active"]
                    .as_u64()
                    .ok_or("无法核实共享 Xberg 的任务：后台状态不完整")?;
                if active > 0 {
                    local.push("共享 Xberg 推理".into());
                }
                Ok(local)
            },
            |tasks| {
                if maintenance.is_some() {
                    return false;
                }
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
        );
        if let Some(reply) = maintenance {
            let response = match &outcome {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err("仍有任务，请先安全停止再维护".into()),
                Err(error) => Err(error.clone()),
            };
            let _ = reply.send(response);
        }
        let _ = events.send(Command::ExitCoordinated(outcome));
    }
}

struct UpdateRequest {
    start: bool,
    response: mpsc::SyncSender<Value>,
    commands: mpsc::Sender<Command>,
}

impl UpdateRequest {
    fn complete(self, result: Result<Option<ExitGuard>, String>) {
        let _ = self.commands.send(Command::UpdateShutdownChecked {
            start: self.start,
            result,
            response: self.response,
        });
    }
}

fn verify_update_handoff<B: Fn(bool) -> Result<(), String>>(
    start: bool,
    broker: B,
    check_idle: impl FnOnce() -> Result<(), String>,
    stop_idle: impl FnOnce(&B) -> Result<ExitGuard, String>,
) -> Result<Option<ExitGuard>, String> {
    broker(false)?;
    if start {
        stop_idle(&broker).map(Some)
    } else {
        check_idle()?;
        Ok(None)
    }
}

impl Service {
    pub(super) fn intake_paused(&self) -> bool {
        self.exit_preparing
            || self.exit_pending.is_some()
            || jchtools_foundation::app_exit::paused()
    }

    fn require_intake(&self) -> Result<(), String> {
        if self.intake_paused() {
            Err("秒启工具箱正在处理退出请求，暂不接受新任务".into())
        } else {
            Ok(())
        }
    }

    fn request_screenshot(&mut self, copy: bool) -> Result<(), String> {
        self.request_screenshot_with(
            copy,
            super::clipboard::sequence_number,
            super::tray::TrayHandle::trigger,
        )
    }

    fn request_screenshot_with(
        &mut self,
        copy: bool,
        sequence_number: impl FnOnce() -> u32,
        trigger: impl FnOnce(&super::tray::TrayHandle, tracing::Span) -> Result<(), ()>,
    ) -> Result<(), String> {
        self.require_intake()?;
        if self.phase != ActivityPhase::Idle {
            self.tray.notice(match self.phase {
                ActivityPhase::Selecting => "正在框选",
                ActivityPhase::Copying => "正在处理图片",
                _ => "正在识别",
            });
            return Ok(());
        }
        let operation_id = crate::logging::new_operation_id();
        let span =
            crate::logging::operation_span_with_id("snap_ocr", "capture_task", &operation_id);
        let started = Instant::now();
        self.diagnostic_task = Some((span.clone(), started));
        let _entered = span.enter();
        #[cfg(feature = "perf-tracing")]
        {
            self.perf_task = Some(if copy {
                tracing::info_span!(
                    target: "perf", "screenshot_copy_task",
                    operation_id = %operation_id, generation = tracing::field::Empty
                )
            } else {
                tracing::info_span!(
                    target: "perf", "screenshot_ocr_task",
                    operation_id = %operation_id, generation = tracing::field::Empty
                )
            });
        }
        tracing::info!(
            event = "ocr_task_started",
            model_state = self.model.as_str(),
            "截图任务开始"
        );
        let generation = self
            .cancel_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        #[cfg(feature = "perf-tracing")]
        if let Some(span) = self.perf_task.as_ref() {
            span.record("generation", generation);
        }
        self.copy_task = copy.then(|| CopyTask {
            generation,
            max_image_bytes: self.settings.max_image_bytes,
            sequence: sequence_number(),
            state: std::sync::Arc::new(std::sync::Mutex::new(CopyState::Active)),
        });
        self.cancel.store(false, Ordering::Release);
        self.phase = ActivityPhase::Selecting;
        {
            #[cfg(feature = "perf-tracing")]
            let task_span = self.task_span();
            #[cfg(feature = "perf-tracing")]
            let _task_entered = task_span.enter();
            self.hide_old();
        }
        if trigger(&self.tray, self.task_span()).is_err() {
            self.handle(Command::CaptureFailed(
                "托盘服务不可用，截图请求未交付".into(),
            ));
        }
        self.refresh_settings();
        Ok(())
    }

    fn local_exit_tasks(&self) -> Vec<String> {
        let mut tasks = Vec::new();
        match self.phase {
            ActivityPhase::Selecting if self.copy_task.is_some() => {
                tasks.push("图片复制框选".into());
            }
            ActivityPhase::Selecting => tasks.push("截图识别框选".into()),
            ActivityPhase::Processing => tasks.push("截图文字识别".into()),
            ActivityPhase::Idle | ActivityPhase::Copying => {}
        }
        if self.phase == ActivityPhase::Copying || !self.copy_jobs.is_empty() {
            tasks.push("截图图片复制".into());
        }
        if self.model == ModelState::Loading {
            tasks.push("截图模型加载".into());
        }
        tasks
    }

    pub(super) fn request_exit(&mut self) {
        self.request_exit_with(None);
    }

    fn request_exit_with(&mut self, maintenance: Option<ExitReply>) {
        self.request_exit_using(
            maintenance,
            Self::open_settings,
            Self::show_local_settings,
            |request| {
                spawn_service_job("jchtools-app-exit", move || request.coordinate(&NativeExit))
            },
        );
    }

    fn request_exit_using(
        &mut self,
        maintenance: Option<ExitReply>,
        open_settings: impl FnOnce(&mut Self),
        show_error: impl FnOnce(&mut Self),
        launch: impl FnOnce(ExitRequest) -> io::Result<()>,
    ) {
        if self.exit_preparing || (self.exit_for_update && !self.stop_retry_needed) {
            if let Some(reply) = maintenance {
                let _ = reply.send(Err("后台正在退出，请稍后维护".into()));
            }
            return;
        }
        if self.exit_pending.is_some() {
            if std::mem::take(&mut self.stop_retry_needed) {
                self.exit_error = None;
                self.stop_worker();
            }
            open_settings(self);
            if let Some(reply) = maintenance {
                let _ = reply.send(Err("后台正在收尾，请稍后维护".into()));
            }
            return;
        }
        self.exit_preparing = true;
        self.exit_error = None;
        let _ = self.work.send(Work::PauseKeepalive);
        let mut local = self.local_exit_tasks();
        if self
            .updates
            .as_ref()
            .is_some_and(super::update::Updates::pause)
        {
            local.push("后台更新检查或下载".into());
        }
        let request = ExitRequest {
            local,
            events: self.commands.clone(),
            maintenance: maintenance.clone(),
        };
        if let Err(error) = launch(request) {
            if let Some(reply) = maintenance {
                let _ = reply.send(Err(error.to_string()));
            }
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
        self.cancel_recognition();
        if let Some(updates) = &self.updates {
            updates.cancel_active();
        }
        if show_progress {
            show(self);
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
                self.stop_updates();
            }
            outcome => {
                self.exit_pending = None;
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
        if let Some(window) = self.settings_window.as_ref() {
            window.set_status_detail_open(true);
        }
    }

    fn updates_active(&self) -> bool {
        self.updates
            .as_ref()
            .is_some_and(super::update::Updates::active)
    }

    fn begin_stop(&mut self) {
        self.stop_updates();
        tracing::info!(
            event = "ocr_service_stopping",
            busy = self.phase != ActivityPhase::Idle,
            model_state = self.model.as_str(),
            "截图后台开始安全停止"
        );
        self.exit_pending = Some(Instant::now());
        if self.phase != ActivityPhase::Idle || self.model == ModelState::Loading {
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
        !self.exit_for_update
            && guard_acquired
            && !self.force_exit_in_progress
            && self.phase == ActivityPhase::Processing
            && self.pending_image.is_none()
            && self.model != ModelState::Loading
            && self.copy_jobs.is_empty()
            && !self.updates_active()
            && self
                .exit_pending
                .is_some_and(|at| elapsed(at) >= Duration::from_secs(10))
    }

    fn check_update_idle(&mut self) -> Result<(), String> {
        self.check_update_idle_with(gui_process_alive)
    }

    fn check_update_idle_with(&mut self, mut alive: impl FnMut(u32) -> bool) -> Result<(), String> {
        if self.intake_paused() {
            return Err("截图后台正在处理退出请求，请稍后重试".into());
        }
        self.gui_tasks.retain(|pid, _| alive(*pid));
        if self.phase != ActivityPhase::Idle
            || self.model == ModelState::Loading
            || !self.copy_jobs.is_empty()
            || self.updates_active()
            || self.gui_tasks.values().any(|busy| *busy)
        {
            return Err("截图后台或工具箱仍有任务，请在任务结束后重试安装".into());
        }
        Ok(())
    }

    fn request_update_shutdown(&mut self, start: bool, response: mpsc::SyncSender<Value>) {
        self.request_update_using(start, response, gui_process_alive, |request| {
            std::thread::Builder::new()
                .name("jchtools-update-handoff".into())
                .spawn(move || {
                    use jchtools_foundation::app_exit::{check_idle_modules, stop_idle_modules};
                    let result = verify_update_handoff(
                        request.start,
                        crate::xberg_runtime::background_control_for_update,
                        check_idle_modules,
                        |broker| stop_idle_modules(|| broker(true)),
                    );
                    request.complete(result);
                })
                .map(|_| ())
        });
    }

    fn request_update_using(
        &mut self,
        start: bool,
        response: mpsc::SyncSender<Value>,
        alive: impl FnMut(u32) -> bool,
        launch: impl FnOnce(UpdateRequest) -> io::Result<()>,
    ) {
        if let Err(error) = self.check_update_idle_with(alive) {
            let _ = response.send(json!({"ok":false,"error":error}));
            return;
        }
        if start {
            if let Err(error) = self.prepare_update_shutdown() {
                let _ = response.send(json!({"ok":false,"error":error}));
                return;
            }
        }
        let request = UpdateRequest {
            start,
            response: response.clone(),
            commands: self.commands.clone(),
        };
        if let Err(error) = launch(request) {
            self.finish_update_shutdown(start, Err(format!("无法验证共享后台：{error}")), response);
        }
    }

    fn prepare_update_shutdown(&mut self) -> Result<(), String> {
        // 在代理验证及停止期间阻止新截图，不提前取消在途业务或停止本服务。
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

    fn finish_update_shutdown(
        &mut self,
        start: bool,
        result: Result<Option<ExitGuard>, String>,
        response: mpsc::SyncSender<Value>,
    ) {
        let reply = self.finish_update_shutdown_with(start, result, Self::status);
        let _ = response.send(reply);
    }

    fn finish_update_shutdown_with(
        &mut self,
        start: bool,
        result: Result<Option<ExitGuard>, String>,
        status: impl FnOnce(&Self) -> Value,
    ) -> Value {
        if start {
            self.exit_stop_sent = false;
            if result.is_err() {
                self.exit_pending = None;
                self.exit_for_update = false;
                if !jchtools_foundation::app_exit::paused() {
                    let _ = self.work.send(Work::ResumeKeepalive);
                    if let Some(updates) = &self.updates {
                        updates.resume();
                    }
                }
            }
        }
        let result = result.and_then(|guard| {
            if start {
                self.exit_guard = guard;
                self.begin_stop();
                Ok(())
            } else {
                self.check_update_idle()
            }
        });
        match result {
            Ok(()) => status(self),
            Err(error) => json!({"ok":false,"error":error}),
        }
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
            || self.phase != ActivityPhase::Idle
            || self.model == ModelState::Loading
            || !self.copy_jobs.is_empty()
            || self.updates_active()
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
        let outcome = match action {
            "ping" | "get-state" => {
                if let (Some(pid), Some(busy)) = (
                    request["gui_pid"]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok()),
                    request["gui_busy"].as_bool(),
                ) {
                    self.gui_tasks.insert(pid, busy);
                }
                Ok(())
            }
            "open-settings" => {
                self.open_settings();
                Ok(())
            }
            "save-settings" => match (
                request.get("hotkey").and_then(Value::as_str),
                request.get("autostart").and_then(Value::as_bool),
            ) {
                (Some(hotkey), Some(enabled)) => self.save_settings(hotkey, enabled),
                _ => Err("缺少有效快捷键或开机启动开关".into()),
            },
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
                .and_then(super::update::Updates::check_now),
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
                match autostart {
                    Some(autostart) => self.status_with_autostart(autostart),
                    None => self.status(),
                }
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
                match request["command"].as_str() {
                    Some("can-shutdown-for-update") => {
                        self.request_update_shutdown(false, response)
                    }
                    Some("shutdown-for-update") => self.request_update_shutdown(true, response),
                    _ => {
                        let _ = response.send(self.pipe(&request));
                    }
                }
            }
            Command::UpdateShutdownChecked {
                start,
                result,
                response,
            } => {
                self.finish_update_shutdown(start, result, response);
            }
            Command::Maintenance(response) => match self.check_update_idle() {
                Ok(()) => self.request_exit_with(Some(response)),
                Err(error) => {
                    let _ = response.send(Err(error));
                }
            },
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
                self.copy_jobs.remove(&generation);
                if self
                    .copy_task
                    .as_ref()
                    .is_some_and(|task| task.generation == generation)
                    && self.phase == ActivityPhase::Copying
                {
                    let limit = self
                        .copy_task
                        .as_ref()
                        .map_or(0, |task| task.max_image_bytes);
                    match outcome {
                        Ok(size) => {
                            #[cfg(feature = "perf-tracing")]
                            let notification_span = self.task_span();
                            self.end_task("success", "clipboard");
                            let message = format!(
                                "已复制，{}.{:03} KB，上限 {}.{:03} KB",
                                size / 1000,
                                size % 1000,
                                limit / 1000,
                                limit % 1000
                            );
                            #[cfg(feature = "perf-tracing")]
                            self.tray.notice_copy_success(message, notification_span);
                            #[cfg(not(feature = "perf-tracing"))]
                            self.tray.notice(message);
                        }
                        Err(reason) => {
                            self.end_task("failed", "image_copy");
                            self.tray.notice(reason);
                        }
                    }
                }
            }
            Command::TrayStopped => {
                self.stop_updates();
                self.settings.warning = Some("托盘服务已退出，截图暂不可用".into());
                if self.phase == ActivityPhase::Selecting {
                    self.handle(Command::CaptureFailed("托盘服务已退出，截图未完成".into()));
                }
            }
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
    /// Command::Image 分支：迟到回执守卫留在 handle 分派处（其提前 return
    /// 需跳过公共收尾），本方法承接其余的截图任务启动逻辑。
    fn handle_image(&mut self, image: BgrImage, work: (i32, i32, i32, i32)) {
        if self.copy_task.is_some() {
            self.handle_copy_image(image, Self::show_progress, super::clipboard::copy_png);
            return;
        }
        self.handle_recognition_image(image, work, Self::show_progress);
    }

    fn handle_recognition_image(
        &mut self,
        image: BgrImage,
        work: (i32, i32, i32, i32),
        show_progress: impl FnOnce(&mut Self, &str) -> Result<(), String>,
    ) {
        self.phase = ActivityPhase::Processing;
        let span = self.task_span();
        let _entered = span.enter();
        if self.exit_pending.is_some() || self.cancel.load(Ordering::Acquire) {
            self.pending_image = None;
            self.end_task("cancelled", "capture");
        } else {
            match self.model {
                ModelState::Loading => {
                    if let Err(reason) = show_progress(self, "等待模型就绪…") {
                        self.end_task("failed", "progress_window");
                        self.tray.notice(reason);
                    } else {
                        self.pending_image = Some((image, work));
                    }
                }
                ModelState::Ready => {
                    self.cancel.store(false, Ordering::Release);
                    if let Err(reason) = show_progress(self, "正在识别…") {
                        self.end_task("failed", "progress_window");
                        self.tray.notice(reason);
                    } else if self
                        .work
                        .send(Work::Recognize(
                            image,
                            work,
                            super::QueuedTaskSpan::new(span.clone(), "ocr_worker"),
                        ))
                        .is_err()
                    {
                        self.end_task("failed", "worker_dispatch");
                        self.tray.notice("推理进程已退出");
                    }
                }
                ModelState::Uninitialized | ModelState::Error => {
                    self.end_task("failed", "model_not_ready");
                    self.tray.notice("模型未就绪，请初始化或在设置中重试加载");
                }
            }
        }
    }
    fn handle_copy_image(
        &mut self,
        image: BgrImage,
        show_progress: impl FnOnce(&mut Self, &str) -> Result<(), String>,
        publish: impl FnOnce(
                &crate::image_copy::CompressedImage,
                u32,
                &std::sync::Mutex<CopyState>,
            ) -> Result<(), String>
            + Send
            + 'static,
    ) {
        #[cfg(feature = "perf-tracing")]
        let perf_span = self.task_span();
        #[cfg(feature = "perf-tracing")]
        let _perf_entered = perf_span.enter();
        if self.exit_pending.is_some() || self.cancel.load(Ordering::Acquire) {
            self.end_task("cancelled", "capture");
            self.tray.notice("已取消截图复制");
            return;
        }
        self.phase = ActivityPhase::Copying;
        if let Err(reason) = show_progress(self, "正在处理图片…") {
            self.end_task("failed", "progress_window");
            self.tray.notice(reason);
            return;
        }
        let Some(task) = self.copy_task.as_ref() else {
            return;
        };
        let generation = task.generation;
        let max_bytes = task.max_image_bytes;
        let sequence = task.sequence;
        let state = std::sync::Arc::clone(&task.state);
        let commands = self.commands.clone();
        let span = self.task_span();
        let context = super::QueuedTaskSpan::new(span, "copy_worker");
        self.copy_jobs.insert(generation);
        std::thread::spawn(move || {
            let span = context.dequeue();
            let _entered = span.enter();
            jchtools_foundation::perf_span!("screenshot_copy_process");
            let outcome = crate::image_copy::compress(&image, max_bytes, || {
                !matches!(
                    *state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    CopyState::Active
                )
            })
            .and_then(|output| {
                if output.byte_len() > max_bytes {
                    return Err("图片处理结果超过上限，未复制；请提高上限或缩小截图区域".into());
                }
                publish(&output, sequence, &state)?;
                Ok(output.byte_len())
            });
            let _ = commands.send(Command::CopyFinished(generation, outcome));
        });
    }
    /// Command::ModelLoaded 分支：字体注册、pending 截图接力与失败降级。
    fn handle_model_loaded(&mut self, outcome: Result<(), LoadFailure>) {
        self.handle_model_loaded_with(outcome, |path| {
            crate::result_window::register_fonts(path).map_err(|reason| reason.to_string())
        });
    }

    fn handle_model_loaded_with(
        &mut self,
        outcome: Result<(), LoadFailure>,
        register_fonts: impl FnOnce(&std::path::Path) -> Result<(), String>,
    ) {
        let previous_model = self.model;
        match outcome {
            Ok(()) => {
                if let Err(reason) = register_fonts(&self.root.join("fonts"))
                // 字体错误属于结果界面阶段，不记录正文或字体路径。
                {
                    self.model = ModelState::Error;
                    tracing::warn!(
                        event = "ocr_font_registration_failed",
                        stage = "result_fonts",
                        error_type = "font_registration",
                        "截图结果字体注册失败"
                    );
                    self.model_error = Some(reason);
                } else {
                    self.model = ModelState::Ready;
                    self.model_error = None;
                    if let Some((image, work)) = self.pending_image.take() {
                        if self.cancel.load(Ordering::Acquire) {
                            self.end_task("cancelled", "waiting_model");
                        } else {
                            if let Some(window) = self.progress.as_ref() {
                                window.set_stage("正在识别…".into());
                            }
                            if self
                                .work
                                .send(Work::Recognize(
                                    image,
                                    work,
                                    super::QueuedTaskSpan::new(self.task_span(), "ocr_worker"),
                                ))
                                .is_err()
                            {
                                self.end_task("failed", "worker_dispatch");
                                self.tray.notice("推理进程已退出");
                            }
                        }
                    }
                }
            }
            Err(failure) => {
                tracing::warn!(
                    event = "ocr_model_unavailable",
                    unconfigured = matches!(failure, LoadFailure::NotConfigured(_)),
                    "截图模型不可用"
                );
                self.model = match failure {
                    LoadFailure::NotConfigured(_) => ModelState::Uninitialized,
                    LoadFailure::Failed(_) => ModelState::Error,
                };
                self.model_error = Some(failure.message().to_owned());
            }
        }
        tracing::info!(
            event = "ocr_model_state_changed",
            old_state = previous_model.as_str(),
            new_state = self.model.as_str(),
            "截图模型状态更新"
        );
        if self.model != ModelState::Ready && self.pending_image.take().is_some() {
            self.end_task("failed", "model_load");
            self.tray.notice(format!(
                "截图组件加载失败：{}",
                self.model_error.as_deref().unwrap_or("未知错误")
            ));
        }
    }
    /// Command::OcrFinished 分支：推理终态收尾。返回 true 表示退出路径已在
    /// 分支内完成收尾，handle 须跳过尾部公共收尾（与原提前 return 语义一致）。
    fn handle_ocr_finished(
        &mut self,
        outcome: Result<Option<String>, OcrError>,
        work: (i32, i32, i32, i32),
    ) -> bool {
        self.handle_ocr_finished_with(outcome, work, |text, work| {
            ResultWindowHandle::show_for_monitor(text, work, copy_text)
                .map_err(|reason| reason.to_string())
        })
    }

    fn handle_ocr_finished_with(
        &mut self,
        outcome: Result<Option<String>, OcrError>,
        work: (i32, i32, i32, i32),
        present: impl FnOnce(&str, (i32, i32, i32, i32)) -> Result<ResultWindowHandle, String>,
    ) -> bool {
        // 推理线程只在原请求真正终态（或确认引擎退出）后投递；
        // 取消 ACK、模型 Ready 和控制管道响应都不能触发此空闲边界。
        let span = self.task_span();
        let _entered = span.enter();
        let terminal_result = match &outcome {
            Ok(Some(_)) => "success",
            Ok(None) => "empty",
            Err(OcrError::Cancelled) => "cancelled",
            Err(_) => "failed",
        };
        self.phase = ActivityPhase::Idle;
        self.hide_progress();
        if self.exit_pending.is_some() {
            self.finish_task(terminal_result, "service_stopping");
            self.stop_worker();
            return true;
        }
        match outcome {
            Ok(Some(text)) => match present(&text, work) {
                Ok(window) => {
                    self.finish_task("success", "result_presented");
                    if let Some(old) = self.result.replace(window) {
                        old.hide_and_clear();
                    }
                    self.old_result_visible = false;
                }
                Err(reason) => {
                    self.finish_task("failed", "result_window");
                    self.restore_old();
                    self.tray.notice(reason);
                }
            },
            Ok(None) => {
                self.finish_task("empty", "infer");
                self.restore_old();
                self.tray.notice("选区内未识别到文字");
            }
            Err(OcrError::Cancelled) => {
                self.finish_task("cancelled", "infer");
                // 原请求现已真实结束，才允许恢复旧结果与重建场景客户端。
                // 后续 snapshot_state 仅决定是否重预热，不用于判断任务终态。
                self.restore_old();
                self.tray.notice("已取消识别");
                // 防御性复位：清掉本请求遗留的取消标志，确保后续
                // 加载/预热周期不被它影响（当前 warm_up 使用函数内
                // 局部标志、不读取服务共享的 self.cancel，且产生
                // pending_image 的路径必先经 request_capture 复位；
                // 此复位为纵深防御，并非修复已知竞态）。
                self.cancel.store(false, Ordering::Release);
                self.begin_model_load();
            }
            Err(OcrError::TimedOut(reason)) => {
                // 请求超时不终止共享引擎；真实终态后保留重试入口，
                // 不对故障环境自动重放本次截图。
                self.finish_task("failed", "timeout");
                self.restore_old();
                self.tray.notice(reason.as_str());
                self.model = ModelState::Error;
                self.model_error = Some(reason);
            }
            Err(OcrError::ProcessExited(reason)) => {
                // 子进程死亡（被误关黑窗、崩溃等）：连接不可复用，模型
                // 从就绪降级为错误并保留重试入口（O-13/O-30），不得继续
                // 冒称就绪导致重试按钮失效。
                self.finish_task("failed", "process_exited");
                self.restore_old();
                self.tray.notice("推理子进程已退出；可在设置中重试加载模型");
                self.model = ModelState::Error;
                self.model_error = Some(reason);
            }
            Err(OcrError::Backend(reason)) => {
                // 单次推理失败只结束本任务，已预热的模型保持就绪（O-13）。
                self.finish_task("failed", "backend");
                self.restore_old();
                self.tray.notice(format!("OCR 识别失败：{reason}"));
            }
            Err(OcrError::ModelFailure(reason)) => {
                self.finish_task("failed", "asset_invalid");
                self.restore_old();
                self.tray.notice("截图模型资产失效；可在设置中重试加载模型");
                self.model = ModelState::Error;
                self.model_error = Some(reason);
            }
            Err(OcrError::Communication(reason)) => {
                self.finish_task("failed", "communication");
                self.restore_old();
                self.tray.notice("截图推理通信失败；可在设置中重试加载模型");
                self.model = ModelState::Error;
                self.model_error = Some(reason);
            }
        }
        false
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

    /// Command::ToggleAutostart 分支：切换截图服务开机启动（S8-01 防迟到回执覆盖）。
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
        // S8-01 复审：pending 回执收尾（commit_settings）会按保存时的
        // 旧意图回写自启开关；pending 期间拒绝切换，避免迟到回执把
        // 用户刚做的开关覆盖回去。
        if self.pending_hotkey.is_some() || self.pending_copy_hotkey.is_some() {
            tracing::info!(
                component = "snap_ocr_service",
                event = "ocr_autostart_toggle_skipped",
                result = "settings_pending",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "热键设置待确认，暂不切换开机启动"
            );
            self.tray
                .notice("快捷键设置等待确认期间暂不能切换开机启动，请稍后再试");
        } else if let Err(reason) =
            current().and_then(|state| save(state != AutostartValue::Current))
        {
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

    use super::*;
    use crate::service::{service_fixture, PendingCopyHotkey};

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
            None,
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
    fn maintenance_never_opens_confirmation_and_invalid_broker_state_fails_closed() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        for (broker_status, error_fragment) in [
            (Ok(json!({"active":1})), "仍有任务"),
            (Ok(json!({"active":"busy"})), "后台状态不完整"),
            (
                Err("连接已关闭".into()),
                "无法核实共享 Xberg 的任务：连接已关闭",
            ),
        ] {
            let (mut service, work, events) = service_fixture(dir.path());
            let (reply, response) = mpsc::sync_channel(1);
            service.model = ModelState::Ready;
            let assessment = ExitAssessment {
                broker_status,
                prompt: std::cell::RefCell::default(),
            };
            service.request_exit_using(
                Some(reply),
                |_| panic!("未提交维护"),
                |_| panic!("调度成功"),
                |request| {
                    request.coordinate(&assessment);
                    Ok(())
                },
            );
            assert!(response
                .try_recv()
                .unwrap()
                .unwrap_err()
                .contains(error_fragment));
            assert!(assessment.prompt.into_inner().is_empty());
            assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
            let Command::ExitCoordinated(outcome) = events.try_recv().unwrap() else {
                panic!("维护未返回终态");
            };
            service.finish_app_exit_with(outcome, |_| {});
            assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
            assert!(!service.intake_paused());
            assert!(!service.cancel.load(Ordering::Acquire));
        }
        Ok(())
    }

    #[test]
    fn failed_exit_thread_restores_admission_and_reports_retry_hint() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        let (reply, response) = mpsc::sync_channel(1);
        service.request_exit_using(
            Some(reply),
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
        assert_eq!(response.try_recv().unwrap(), Err("不能创建线程".into()));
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
        service.request_exit_using(
            None,
            |_| {},
            |_| panic!("已可重试"),
            |_| panic!("无需重新协调"),
        );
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
        service.stop_worker();
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let (reply, response) = mpsc::sync_channel(1);
        service.request_exit_using(
            Some(reply),
            |_| {},
            |_| panic!("重试不报失败"),
            |_| panic!("已有退出请求，不能启动新协调"),
        );
        assert!(response
            .try_recv()
            .unwrap()
            .unwrap_err()
            .contains("正在收尾"));
        assert!(matches!(work.try_recv(), Ok(Work::Stop)));
        let mut quit = false;
        let ((), events) = crate::service::record_test_logs(|| {
            service.complete_exit_with(|_| Ok(()), || quit = true, |_| panic!("清理成功"));
        });
        assert!(quit);
        assert!(service.diagnostic_task.is_none());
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
    fn update_preflight_checks_modules_only_after_confirming_engine_idle() {
        let busy_engine = verify_update_handoff(
            false,
            |_| Err("引擎正在识别".into()),
            || panic!("共享引擎未空闲"),
            |_| panic!("预检不停止模块"),
        );
        assert!(matches!(busy_engine, Err(reason) if reason == "引擎正在识别"));
        let busy_modules = verify_update_handoff(
            true,
            |stopping| {
                assert!(!stopping);
                Ok(())
            },
            || panic!("提交使用停止前预检"),
            |_| Err("其他模块正在运行".into()),
        );
        assert!(matches!(busy_modules, Err(reason) if reason == "其他模块正在运行"));
        let lost_engine = verify_update_handoff(
            true,
            |stopping| {
                if stopping {
                    Err("无法确认引擎退出".into())
                } else {
                    Ok(())
                }
            },
            || panic!("提交使用停止前预检"),
            |stop| {
                stop(true)?;
                panic!("未确认引擎退出时不能发放退出租约")
            },
        );
        assert!(matches!(lost_engine, Err(reason) if reason == "无法确认引擎退出"));
        assert!(matches!(
            verify_update_handoff(
                false,
                |stopping| {
                    assert!(!stopping);
                    Ok(())
                },
                || Ok(()),
                |_| panic!("只预检")
            ),
            Ok(None)
        ));
    }

    #[test]
    fn update_dispatch_failure_unblocks_service_and_late_preflight_success_rechecks_busy_state(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, results) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (send, response) = mpsc::sync_channel(1);
        service.request_update_using(
            true,
            send,
            |_| false,
            |_| Err(io::Error::other("预检线程故障")),
        );
        assert!(response.try_recv().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("预检线程故障"));
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.intake_paused());

        let (send, response) = mpsc::sync_channel(1);
        service.request_update_using(
            false,
            send,
            |_| false,
            |request| {
                request.complete(Ok(None));
                Ok(())
            },
        );
        service.phase = ActivityPhase::Copying;
        service.handle(results.try_recv().unwrap());
        assert_eq!(response.try_recv().unwrap()["ok"], false);
        assert_eq!(service.phase, ActivityPhase::Copying);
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
            for action in ["can-shutdown-for-update", "shutdown-for-update"] {
                let (reply, response) = mpsc::sync_channel(1);
                service.handle(Command::Pipe(
                    json!({"command":action}),
                    reply,
                    tracing::Span::none(),
                ));
                let answer = response.try_recv().unwrap();
                assert_eq!(answer["ok"], false);
                assert!(answer["error"].as_str().unwrap().contains("仍有任务"));
                assert!(!service.intake_paused());
                assert!(!service.cancel.load(Ordering::Acquire));
                assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
            }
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
            None,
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
    fn competing_capture_keeps_its_original_generation_and_cancelled_image_never_reaches_ocr(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(true, || 57, |_, _| Ok(()))
            .unwrap();
        let first = service.copy_task.as_ref().unwrap().generation;
        let copy_state = service.copy_task.as_ref().unwrap().state.clone();
        service
            .request_screenshot_with(
                false,
                || panic!("OCR 不读取剪贴板"),
                |_, _| panic!("不重入选区"),
            )
            .unwrap();
        assert_eq!(service.copy_task.as_ref().unwrap().generation, first);
        assert_eq!(service.local_exit_tasks(), ["图片复制框选"]);
        service.handle(Command::CancelledSelection);
        assert_eq!(*copy_state.lock().unwrap(), CopyState::Cancelled);
        service.handle(Command::Image(pixel(), MONITOR));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service
            .request_screenshot_with(false, || panic!("OCR 不读取剪贴板"), |_, _| Err(()))
            .unwrap();
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(service.diagnostic_task.is_none());
        assert_ne!(service.cancel_generation.load(Ordering::Acquire), first);
        Ok(())
    }

    #[test]
    fn delayed_model_readiness_releases_exact_pending_image_once() -> std::io::Result<()> {
        crate::init_model_platform();
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        let progress = crate::result_window::ProgressWindow::new().unwrap();
        progress.set_stage("等待模型就绪…".into());
        service.progress = Some(progress);
        service.phase = ActivityPhase::Selecting;
        service.handle_recognition_image(pixel(), MONITOR, |_, stage| {
            assert_eq!(stage, "等待模型就绪…");
            Ok(())
        });
        assert_eq!(service.phase, ActivityPhase::Processing);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.handle_model_loaded_with(Ok(()), |_| Ok(()));
        assert_eq!(
            service.progress.as_ref().unwrap().get_stage().as_str(),
            "正在识别…"
        );
        let Work::Recognize(queued, bounds, _) = work.try_recv().unwrap() else {
            panic!("模型就绪后必须交付截图");
        };
        assert_eq!(bounds, MONITOR);
        assert_eq!(queued.bgr_pixels(), &[7, 35, 152]);
        service.handle_model_loaded_with(Ok(()), |_| Ok(()));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(service.model, ModelState::Ready);
        Ok(())
    }

    #[test]
    fn font_failure_or_cancelled_pending_image_does_not_dispatch_to_worker() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        for cancel in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            service.phase = ActivityPhase::Selecting;
            service.handle_recognition_image(pixel(), MONITOR, |_, _| Ok(()));
            service.cancel.store(cancel, Ordering::Release);
            service.handle_model_loaded_with(Ok(()), |_| {
                if cancel {
                    Ok(())
                } else {
                    Err("界面字体不可用".into())
                }
            });
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.pending_image.is_none());
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert_eq!(
                service.model,
                if cancel {
                    ModelState::Ready
                } else {
                    ModelState::Error
                }
            );
            if !cancel {
                assert_eq!(service.model_error.as_deref(), Some("界面字体不可用"));
            }
        }
        Ok(())
    }

    #[test]
    fn waiting_capture_is_released_if_loading_fails_or_worker_disconnects() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let autostart = Ok(AutostartValue::Absent);
        for load_failure in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            service
                .request_screenshot_with(false, || unreachable!(), |_, _| Ok(()))
                .unwrap();
            service.handle_recognition_image(pixel(), MONITOR, |_, _| Ok(()));
            assert!(service.pending_image.is_some());
            if load_failure {
                service.handle(Command::ModelLoaded(Err(LoadFailure::Failed(
                    "模型文件无法读取".into(),
                ))));
                let state =
                    service.pipe_with_autostart(&json!({"command":"get-state"}), Some(&autostart));
                assert_eq!(state["model"], "error");
                assert_eq!(state["error"], "模型文件无法读取");
                assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
            } else {
                drop(work);
                service.handle_model_loaded_with(Ok(()), |_| Ok(()));
            }
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.pending_image.is_none());
            assert!(service.diagnostic_task.is_none());
        }
        Ok(())
    }

    #[test]
    fn abandoned_copy_selection_never_starts_publication() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for exiting in [false, true] {
            let (mut service, work, events) = service_fixture(dir.path());
            service.model = ModelState::Ready;
            service
                .request_screenshot_with(true, || 14, |_, _| Ok(()))
                .unwrap();
            let state = service.copy_task.as_ref().unwrap().state.clone();

            if exiting {
                // 关闭已提交，但托盘仍可送达此前完成的框选。
                service.exit_pending = Some(Instant::now());
                service.handle(Command::Image(pixel(), MONITOR));
                assert!(matches!(work.try_recv(), Ok(Work::Stop)));
            } else {
                service.handle_copy_image(
                    pixel(),
                    |_, _| Err("无法显示复制进度".into()),
                    |_, _, _| panic!("进度窗口打开失败后不能发布"),
                );
                assert!(!service.intake_paused());
            }

            assert_eq!(*state.lock().unwrap(), CopyState::Cancelled);
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.copy_task.is_none());
            assert!(service.copy_jobs.is_empty());
            assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        Ok(())
    }

    #[test]
    fn ready_recognition_holds_capture_admission_until_terminal_result() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(false, || unreachable!(), |_, _| Ok(()))
            .unwrap();
        let first_generation = service.cancel_generation.load(Ordering::Acquire);
        service.handle_recognition_image(pixel(), MONITOR, |_, stage| {
            assert_eq!(stage, "正在识别…");
            Ok(())
        });
        let Work::Recognize(image, bounds, _) = work.try_recv().unwrap() else {
            panic!("模型已就绪时应直接交付识别");
        };
        assert_eq!(image.bgr_pixels(), &[7, 35, 152]);
        assert_eq!(bounds, MONITOR);
        let autostart = Ok(AutostartValue::Absent);
        let busy =
            service.pipe_with_autostart(&json!({"command":"copy-capture"}), Some(&autostart));
        assert_eq!(busy["task"], "recognizing");
        assert_eq!(
            service.cancel_generation.load(Ordering::Acquire),
            first_generation
        );
        assert!(service.copy_task.is_none());
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));

        service.handle(Command::OcrFinished(Ok(None), MONITOR));
        service
            .request_screenshot_with(true, || 23, |_, _| Ok(()))
            .unwrap();
        let next = service.copy_task.as_ref().unwrap();
        assert_ne!(next.generation, first_generation);
        assert_eq!(next.sequence, 23);
        assert_eq!(service.phase, ActivityPhase::Selecting);
        Ok(())
    }

    #[test]
    fn recognized_image_with_no_live_worker_or_progress_aborts_cleanly() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for progress in [Ok(()), Err("无法显示进度".into())] {
            let (mut service, work, _) = service_fixture(dir.path());
            drop(work);
            service.model = ModelState::Ready;
            service
                .request_screenshot_with(false, || unreachable!(), |_, _| Ok(()))
                .unwrap();
            service.handle_recognition_image(pixel(), MONITOR, |_, _| progress);
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.diagnostic_task.is_none());
        }
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Uninitialized;
        service.handle(Command::CaptureRequested);
        service.handle_recognition_image(pixel(), MONITOR, |_, _| panic!("模型不可用不能开始识别"));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn copy_task_publishes_original_colors_if_within_budget_and_never_publishes_oversize(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for limit in [512, 1] {
            let (mut service, _, events) = service_fixture(dir.path());
            service.settings.max_image_bytes = limit;
            service
                .request_screenshot_with(true, || 16, |_, _| Ok(()))
                .unwrap();
            let state = service.copy_task.as_ref().unwrap().state.clone();
            service.handle_copy_image(
                pixel(),
                |_, stage| {
                    assert!(stage.contains("处理图片"));
                    Ok(())
                },
                move |result, sequence, state| {
                    assert_eq!(sequence, 16);
                    assert!(result.byte_len() <= limit);
                    assert_eq!(result.rgb, [152, 35, 7]);
                    *state.lock().unwrap() = CopyState::Published;
                    Ok(())
                },
            );
            let finished = events.recv_timeout(Duration::from_secs(2)).unwrap();
            match &finished {
                Command::CopyFinished(_, Ok(bytes)) => assert!(limit == 512 && *bytes > 1),
                Command::CopyFinished(_, Err(reason)) => {
                    assert!(limit == 1 && reason.contains("上限"))
                }
                _ => panic!("未收到图片复制终态"),
            }
            service.handle(finished);
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.copy_jobs.is_empty());
            assert_eq!(
                *state.lock().unwrap(),
                if limit == 512 {
                    CopyState::Published
                } else {
                    CopyState::Cancelled
                }
            );
        }
        Ok(())
    }

    #[test]
    fn result_preserves_layout_and_monitor_but_shutdown_suppresses_presentation(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for exiting in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            service.model = ModelState::Ready;
            service.phase = ActivityPhase::Processing;
            service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
            service.exit_pending = exiting.then(Instant::now);
            let previous = ResultWindowHandle::in_memory("旧结果", MONITOR).unwrap();
            let old = previous.as_weak().upgrade().unwrap();
            service.result = Some(previous);
            service.hide_old();
            service.release_closed_result();
            assert!(service.old_result_visible && !old.window().is_visible());
            assert_eq!(
                service.handle_ocr_finished_with(
                    Ok(Some("第一行\n第二行".into())),
                    MONITOR,
                    |text, bounds| {
                        assert!(!exiting, "停止期间不能展示结果");
                        assert_eq!(bounds, MONITOR);
                        ResultWindowHandle::in_memory(text, bounds)
                    }
                ),
                exiting
            );
            assert!(service.diagnostic_task.is_none());
            assert_eq!(service.phase, ActivityPhase::Idle);
            if exiting {
                assert!(matches!(work.try_recv(), Ok(Work::Stop)));
                assert!(!old.window().is_visible());
                service.complete_exit_with(|_| Ok(()), || {}, |_| panic!("托盘已停止"));
                assert!(service.result.is_none());
                assert!(old.get_ocr_text().is_empty());
            } else {
                assert!(old.get_ocr_text().is_empty());
                assert!(!service.old_result_visible);
                assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
                let window = service
                    .result
                    .as_ref()
                    .unwrap()
                    .as_weak()
                    .upgrade()
                    .unwrap();
                assert_eq!(window.get_ocr_text().as_str(), "第一行\n第二行");
                service.hide_old();
                service.phase = ActivityPhase::Processing;
                service.handle_ocr_finished(Ok(None), MONITOR);
                assert!(window.window().is_visible());
                assert_eq!(window.get_ocr_text().as_str(), "第一行\n第二行");
                window.invoke_close_requested();
                service.release_closed_result();
                assert!(service.result.is_none());
                assert!(window.get_ocr_text().is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn update_handoff_requires_idle_gui_and_recovers_admission_after_failed_preflight(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, events) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (reply, response) = mpsc::sync_channel(1);
        let status = service.pipe_with_autostart(
            &json!({"command":"ping","gui_pid":31,"gui_busy":true}),
            Some(&Ok(AutostartValue::Absent)),
        );
        assert_eq!(status["ok"], true);
        for heartbeat in [
            json!({"command":"get-state","gui_pid":31,"gui_busy":"false"}),
            json!({"command":"ping","gui_pid":4_294_967_327u64,"gui_busy":false}),
        ] {
            let state = service.pipe_with_autostart(&heartbeat, Some(&Ok(AutostartValue::Absent)));
            assert_eq!(state["ok"], true);
            assert!(service.check_update_idle_with(|pid| pid == 31).is_err());
        }
        assert!(service.check_update_idle_with(|_| false).is_ok());
        service.request_update_using(
            true,
            reply,
            |_| false,
            |request| {
                request.complete(Err("共享模块仍有任务".into()));
                Ok(())
            },
        );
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
        assert_eq!(response.try_recv().unwrap()["error"], "共享模块仍有任务");
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(!service.intake_paused());
        service.prepare_update_shutdown().unwrap();
        assert!(matches!(work.try_recv(), Ok(Work::PauseKeepalive)));
        let reply = service.finish_update_shutdown_with(true, Ok(None), |service| {
            service.status_with_autostart(&Ok(AutostartValue::Absent))
        });
        assert_eq!(reply["exiting"], true);
        let started = service.exit_pending.unwrap();
        service.stop_worker_with_clock(|| started + Duration::from_millis(1999));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        service.stop_worker_with_clock(|| started + Duration::from_secs(2));
        assert!(matches!(work.try_recv(), Ok(Work::StopAfterUpdateHandoff)));
        Ok(())
    }

    #[test]
    fn busy_copy_refuses_settings_changes_and_ipc_cancel_is_safe_while_clipboard_has_not_published(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service
            .request_screenshot_with(true, || 8, |_, _| Ok(()))
            .unwrap();
        let first = service.copy_task.as_ref().unwrap();
        let first_generation = first.generation;
        let publication = first.state.clone();
        service.phase = ActivityPhase::Copying;
        service.copy_jobs.insert(first_generation);
        let autostart = Ok(AutostartValue::Absent);
        for request in [
            json!({"command":"save-settings","hotkey":"Ctrl+Shift+F9","autostart":true}),
            json!({"command":"save-copy-settings","copy_hotkey":"Ctrl+Shift+F9","max_image_bytes":900}),
        ] {
            let json = service.pipe_with_autostart(&request, Some(&autostart));
            assert!(json["error"].as_str().unwrap().contains("等待当前截图任务"));
        }
        let competing =
            service.pipe_with_autostart(&json!({"command":"copy-capture"}), Some(&autostart));
        assert_eq!(competing["task"], "copying");
        assert!(std::sync::Arc::ptr_eq(
            &publication,
            &service.copy_task.as_ref().unwrap().state
        ));
        let cancelled = service.pipe_with_autostart(&json!({"command":"cancel"}), Some(&autostart));
        assert_eq!(cancelled["task"], "idle");
        assert_eq!(*publication.lock().unwrap(), CopyState::Cancelled);
        assert!(service.copy_jobs.contains(&first_generation));
        assert!(!dir.path().join("settings.json").exists());

        service
            .request_screenshot_with(true, || 9, |_, _| Ok(()))
            .unwrap();
        let second = service.copy_task.as_ref().unwrap();
        let second_generation = second.generation;
        let second_publication = second.state.clone();
        service.phase = ActivityPhase::Copying;
        service.copy_jobs.insert(second_generation);
        service.handle(Command::CopyFinished(
            first_generation,
            Err("已取消".into()),
        ));
        assert_eq!(service.phase, ActivityPhase::Copying);
        assert_eq!(
            service.copy_task.as_ref().unwrap().generation,
            second_generation
        );
        assert_eq!(*second_publication.lock().unwrap(), CopyState::Active);
        assert!(!service.copy_jobs.contains(&first_generation));
        assert!(service.copy_jobs.contains(&second_generation));

        *second_publication.lock().unwrap() = CopyState::Published;
        service.handle(Command::CancelRecognition);
        assert_eq!(service.phase, ActivityPhase::Copying);
        assert!(!service.cancel.load(Ordering::Acquire));
        service.handle(Command::CopyFinished(second_generation, Ok(512)));
        assert_eq!(*second_publication.lock().unwrap(), CopyState::Published);
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(service.copy_jobs.is_empty());
        Ok(())
    }

    #[test]
    fn monitor_lost_before_presenting_result_aborts_display_without_poisoning_loaded_model(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.phase = ActivityPhase::Processing;
        service.model = ModelState::Ready;
        service.old_result_visible = true;
        service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
        let ((), logs) = crate::service::record_test_logs(|| {
            // 屏幕切换后失效的零宽工作区在创建窗口之前被拒绝。
            service.handle(Command::OcrFinished(
                Ok(Some("截图结果".into())),
                (0, 0, 0, 900),
            ));
        });
        assert!(logs.iter().any(|event| event
            .get("stage")
            .is_some_and(|stage| stage == "result_window")));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert_eq!(service.model, ModelState::Ready);
        assert!(service.result.is_none());
        assert!(!service.old_result_visible);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn control_pipe_reports_late_model_and_validates_before_mutating_configuration(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        let autostart_value = Ok(AutostartValue::Absent);
        let autostart = Some(&autostart_value);
        for (request, reason) in [
            (
                json!({"command":"save-settings", "hotkey":42}),
                "缺少有效快捷键",
            ),
            (
                json!({
                    "command":"save-copy-settings",
                    "copy_hotkey":"Ctrl+Shift+F9",
                    "max_image_bytes":0
                }),
                "正整数字节数",
            ),
            (json!({"command":"attach-main-exe"}), "缺少主程序路径"),
            (
                json!({"command":"attach-main-exe", "path":"JchTools.exe"}),
                "主程序路径无效",
            ),
            (json!({"command":"check-updates"}), "未启用正式版后台更新"),
            (json!({"command":"unexpected"}), "未知的截图服务命令"),
        ] {
            let (reply, response) = mpsc::sync_channel(1);
            service.handle(Command::Pipe(request, reply, tracing::Span::none()));
            let rejected = response.try_recv().unwrap();
            assert_eq!(rejected["ok"], false);
            assert!(rejected["error"].as_str().unwrap().contains(reason));
        }
        let prior = service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
        let rejected = service.pipe_with_autostart(
            &json!({
                "command":"save-copy-settings",
                "copy_hotkey":"Ctrl+Shift+F9",
                "max_image_bytes":900
            }),
            autostart,
        );
        assert_eq!(rejected["ok"], false);
        assert!(rejected["error"]
            .as_str()
            .unwrap()
            .contains("托盘服务已退出"));
        let preserved = service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
        assert_eq!(preserved["copy_hotkey"], prior["copy_hotkey"]);
        assert_eq!(preserved["max_image_bytes"], prior["max_image_bytes"]);
        assert_eq!(preserved["copy_settings_error"], rejected["error"]);
        assert!(!dir.path().join("settings.json").exists());
        assert!(!dir.path().join("launcher.json").exists());
        service.handle(Command::ModelLoaded(Err(LoadFailure::NotConfigured(
            "尚未安装模型".into(),
        ))));
        let state = service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
        assert_eq!(state["model"], "uninitialized");
        assert_eq!(state["error"], "尚未安装模型");
        let state = service.pipe_with_autostart(&json!({"command":"retry-load"}), autostart);
        assert_eq!(state["model"], "loading");
        assert!(matches!(work.try_recv(), Ok(Work::Load(_))));
        let state = service.pipe_with_autostart(&json!({"command":"capture"}), autostart);
        assert_eq!(
            state["task"], "idle",
            "托盘已退出不能留下等待框选的悬挂任务"
        );
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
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
                assert_eq!(service.local_exit_tasks(), ["截图识别框选"]);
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
    fn cancelled_selection_and_progress_failure_leave_no_pending_work_to_release_on_ready(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for cancel in [false, true] {
            let (mut service, work, _) = service_fixture(dir.path());
            service
                .request_screenshot_with(false, || unreachable!(), |_, _| Ok(()))
                .unwrap();
            service.cancel.store(cancel, Ordering::Release);
            let mut requested_progress = false;
            let ((), entries) = crate::service::record_test_logs(|| {
                service.handle_recognition_image(pixel(), MONITOR, |_, _| {
                    requested_progress = true;
                    Err("无法显示识别进度".into())
                });
            });
            assert_eq!(requested_progress, !cancel);
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.pending_image.is_none());
            assert!(entries
                .iter()
                .any(|fields| fields.get("stage").is_some_and(|stage| {
                    stage == if cancel { "capture" } else { "progress_window" }
                })));
            service.handle_model_loaded_with(Ok(()), |_| Ok(()));
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        Ok(())
    }

    #[test]
    fn recognition_terminal_status_only_requires_reload_when_client_cannot_be_reused(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let autostart = Ok(AutostartValue::Absent);
        for (outcome, degraded_reason) in [
            (Ok(None), None),
            (Err(OcrError::Backend("本次输入无法识别".into())), None),
            (Err(OcrError::TimedOut("识别超时".into())), Some("识别超时")),
            (
                Err(OcrError::ProcessExited("推理进程异常退出".into())),
                Some("推理进程异常退出"),
            ),
            (
                Err(OcrError::ModelFailure("模型资产已失效".into())),
                Some("模型资产已失效"),
            ),
            (
                Err(OcrError::Communication("代理已断开".into())),
                Some("代理已断开"),
            ),
        ] {
            let (mut service, work, _) = service_fixture(dir.path());
            service.model = ModelState::Ready;
            service.phase = ActivityPhase::Processing;
            service.old_result_visible = true;
            service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
            service.handle(Command::OcrFinished(outcome, MONITOR));
            let state =
                service.pipe_with_autostart(&json!({"command":"get-state"}), Some(&autostart));
            assert_eq!(state["task"], "idle");
            assert_eq!(state["error"].as_str(), degraded_reason);
            assert!(service.diagnostic_task.is_none());
            assert!(!service.old_result_visible, "恢复旧结果后清除暂存标记");
            assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));

            service.handle(Command::RetryModel);
            if degraded_reason.is_some() {
                assert_eq!(state["model"], "error");
                assert_eq!(service.model, ModelState::Loading);
                assert!(service.model_error.is_none());
                assert!(matches!(work.try_recv(), Ok(Work::Load(_))));
                assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
            } else {
                assert_eq!(state["model"], "ready");
                assert_eq!(service.model, ModelState::Ready);
                assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
            }
        }
        Ok(())
    }

    #[test]
    fn cancelled_ocr_only_reloads_after_worker_confirms_terminal_result() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.phase = ActivityPhase::Processing;
        service.cancel.store(true, Ordering::Release);
        service.diagnostic_task = Some((tracing::Span::none(), Instant::now()));
        let autostart = Ok(AutostartValue::Absent);

        let running =
            service.pipe_with_autostart(&json!({"command":"retry-load"}), Some(&autostart));
        assert_eq!(running["task"], "recognizing");
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));

        service.handle(Command::OcrFinished(Err(OcrError::Cancelled), MONITOR));
        let terminal =
            service.pipe_with_autostart(&json!({"command":"get-state"}), Some(&autostart));
        assert_eq!(terminal["task"], "idle");
        assert_eq!(terminal["model"], "loading");
        assert!(service.diagnostic_task.is_none());
        assert!(!service.cancel.load(Ordering::Acquire));
        assert!(matches!(work.try_recv(), Ok(Work::Load(_))));
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    #[test]
    fn pending_shortcut_prevents_autostart_toggle_until_transaction_finishes() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.pending_copy_hotkey = Some(PendingCopyHotkey::Restoring {
            new_hotkey: "Ctrl+Shift+F9".into(),
        });
        let (_, logs) = crate::service::record_test_logs(|| {
            service.toggle_autostart_with(
                || panic!("待确认期间不应读取自启"),
                |_| panic!("待确认期间不能修改自启"),
            );
        });
        assert!(logs
            .iter()
            .any(|log| log.get("result").is_some_and(|v| v == "settings_pending")));
        service.handle(Command::CopyHotkeyReplaced(Ok(())));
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
        service.handle(Command::Maintenance(send));
        assert!(reply.try_recv().unwrap().unwrap_err().contains("仍有任务"));
        assert_eq!(service.phase, ActivityPhase::Copying);
        assert!(!service.cancel.load(Ordering::Acquire));
        service.exit_preparing = true;
        let (maintenance, response) = mpsc::sync_channel(1);
        service.request_exit_using(
            Some(maintenance),
            |_| panic!("不应打开收尾界面"),
            |_| panic!("已有退出请求不是协调失败"),
            |_| panic!("不能启动第二次退出协调"),
        );
        assert_eq!(
            response.try_recv().unwrap(),
            Err("后台正在退出，请稍后维护".into())
        );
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
}
