//! 截图框选、识别及图片复制任务的执行与回执。

use std::sync::atomic::Ordering;
use std::time::Instant;

use super::clipboard::copy_text;
use super::{ActivityPhase, Command, CopyState, CopyTask, LoadFailure, ModelState, OcrError, Service, Work};
use crate::capture_win::BgrImage;
use crate::result_window::ResultWindowHandle;

impl Service {
    pub(super) fn request_screenshot(&mut self, copy: bool) -> Result<(), String> {
        self.request_screenshot_with(
            copy,
            super::clipboard::sequence_number,
            super::tray::TrayHandle::trigger,
        )
    }

    pub(super) fn request_screenshot_with(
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
        self.set_screenshot_phase(ActivityPhase::Selecting);
        {
            #[cfg(feature = "perf-tracing")]
            let task_span = self.task_span();
            #[cfg(feature = "perf-tracing")]
            let _task_entered = task_span.enter();
            self.hide_old();
        }
        if trigger(&self.tray, self.task_span()).is_err() {
            let reason = "托盘服务不可用，截图请求未交付";
            tracing::error!(
                event = "ocr_capture_dispatch_failed",
                generation,
                copy,
                error = reason,
                "截图请求交付失败"
            );
            self.handle(Command::CaptureFailed(reason.into()));
            return Err(reason.into());
        }
        self.refresh_settings();
        Ok(())
    }

    pub(super) fn handle_copy_finished(&mut self, generation: u64, outcome: Result<usize, String>) {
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

    /// Command::Image 分支：迟到回执守卫留在 handle 分派处（其提前 return
    /// 需跳过公共收尾），本方法承接其余的截图任务启动逻辑。
    pub(super) fn handle_image(&mut self, image: BgrImage, work: (i32, i32, i32, i32)) {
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
        self.set_screenshot_phase(ActivityPhase::Processing);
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
                        self.publish_capture_busy_hint();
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
        self.set_screenshot_phase(ActivityPhase::Copying);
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
    pub(super) fn handle_model_loaded(&mut self, outcome: Result<(), LoadFailure>) {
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
                            self.set_screenshot_phase(ActivityPhase::Processing);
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
    pub(super) fn handle_ocr_finished(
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
        let outcome = if outcome.is_ok() && self.cancel.load(Ordering::Acquire) {
            Err(OcrError::Cancelled)
        } else {
            outcome
        };
        let terminal_result = match &outcome {
            Ok(Some(_)) => "success",
            Ok(None) => "empty",
            Err(OcrError::Cancelled) => "cancelled",
            Err(OcrError::Busy(_)) => "busy",
            Err(_) => "failed",
        };
        self.hide_progress();
        if self.exit_pending.is_some() {
            self.finish_task(terminal_result, "service_stopping");
            self.set_screenshot_phase(ActivityPhase::Idle);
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
                self.show_ocr_feedback("选区内未识别到文字");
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
            Err(OcrError::Busy(reason)) => {
                self.finish_task("busy", "scene_busy");
                self.restore_old();
                self.tray.notice(format!("截图推理暂时被占用，请稍后重试：{reason}"));
            }
            Err(OcrError::Backend(reason)) => {
                // 单次推理失败只结束本任务，已预热的模型保持就绪（O-13）。
                self.finish_task("failed", "backend");
                self.restore_old();
                self.show_ocr_feedback(&format!("OCR 识别失败：{reason}"));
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
        self.set_screenshot_phase(ActivityPhase::Idle);
        false
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::service::{autostart::AutostartValue, service_fixture};
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    use serde_json::json;
    use slint::ComponentHandle;

    const MONITOR: (i32, i32, i32, i32) = (-960, 30, 800, 500);

    fn pixel() -> BgrImage {
        BgrImage::from_vec(1, 1, vec![7, 35, 152]).unwrap()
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
        assert_eq!(service.phase, ActivityPhase::Selecting);
        service.handle(Command::CancelledSelection);
        assert_eq!(*copy_state.lock().unwrap(), CopyState::Cancelled);
        service.handle(Command::Image(pixel(), MONITOR));
        assert_eq!(service.phase, ActivityPhase::Idle);
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
        for copy in [false, true] {
            let result = service.request_screenshot_with(
                copy,
                || {
                    assert!(copy, "OCR 不读取剪贴板");
                    58
                },
                |_, _| Err(()),
            );
            assert_eq!(result, Err("托盘服务不可用，截图请求未交付".into()));
            assert_eq!(service.phase, ActivityPhase::Idle);
            assert!(service.diagnostic_task.is_none());
            assert!(service.copy_task.is_none());
        }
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
    fn cancel_before_presentation_suppresses_a_completed_recognition() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        service.phase = ActivityPhase::Processing;
        let previous = ResultWindowHandle::in_memory("旧结果", MONITOR).unwrap();
        let old = previous.as_weak().upgrade().unwrap();
        service.result = Some(previous);
        service.hide_old();
        service.cancel_recognition();
        assert!(!service.handle_ocr_finished_with(
            Ok(Some("迟到的新结果".into())),
            MONITOR,
            |_, _| panic!("已接受取消，不得展示新结果"),
        ));
        assert!(old.window().is_visible());
        assert_eq!(old.get_ocr_text().as_str(), "旧结果");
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
                assert_eq!(old.get_ocr_text().as_str(), "旧结果");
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
            json!({"command":"save-settings","hotkey":"Ctrl+Shift+F9"}),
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
        assert_eq!(
            state["error"],
            format!("{}\n尚未安装模型", rejected["error"].as_str().unwrap())
        );
        assert_eq!(state["copy_settings_error"], rejected["error"]);
        let state = service.pipe_with_autostart(&json!({"command":"retry-load"}), autostart);
        assert_eq!(state["model"], "loading");
        assert!(matches!(work.try_recv(), Ok(Work::Load(_))));
        let rejected = service.pipe_with_autostart(&json!({"command":"capture"}), autostart);
        assert_eq!(rejected["ok"], false);
        assert_eq!(rejected["error"], "托盘服务不可用，截图请求未交付");
        let state = service.pipe_with_autostart(&json!({"command":"get-state"}), autostart);
        assert_eq!(state["ok"], true);
        assert_eq!(
            state["task"], "idle",
            "托盘已退出不能留下等待框选的悬挂任务"
        );
        assert!(matches!(work.try_recv(), Err(mpsc::TryRecvError::Empty)));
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
}
