//! 共享 Xberg 推理承接：资产校验、连接与预热、识别、后台推理线程与停止重试。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{Command, LoadFailure, OcrError, Work};
use crate::capture_win::BgrImage;
use crate::shared_xberg::{ClientError, SharedXbergClient, SnapshotImage, SnapshotState};

pub(super) const WORKER_STOP_ATTEMPTS: usize = 3;

pub(super) fn stop_background_with_retry<F>(control: F) -> Result<(), String>
where
    F: FnMut() -> Result<Value, String>,
{
    stop_background_retrying(control, std::thread::sleep)
}

pub(super) fn stop_background_retrying(
    mut control: impl FnMut() -> Result<Value, String>,
    mut wait: impl FnMut(Duration),
) -> Result<(), String> {
    let started = Instant::now();
    let mut reason = String::new();
    for attempt in 0..WORKER_STOP_ATTEMPTS {
        tracing::info!(
            event = "ocr_stop_attempt_started",
            attempt = attempt + 1,
            "请求停止共享后台"
        );
        match control().and_then(crate::xberg_runtime::checked) {
            Ok(state) if state["running"] == false => {
                tracing::info!(
                    event = "ocr_stop_completed",
                    attempt = attempt + 1,
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "共享后台已停止"
                );
                return Ok(());
            }
            Ok(_) => reason = "无法确认代理进程已经退出".into(),
            Err(error) => reason = error,
        }
        tracing::warn!(
            event = "ocr_stop_attempt_failed",
            attempt = attempt + 1,
            elapsed_ms = crate::logging::elapsed_ms(started),
            error_type = "not_stopped",
            "共享后台停止未完成"
        );
        if attempt + 1 < WORKER_STOP_ATTEMPTS {
            wait(Duration::from_millis(200));
        }
    }
    tracing::warn!(
        event = "ocr_stop_exhausted",
        attempts = WORKER_STOP_ATTEMPTS,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "共享后台停止重试耗尽"
    );
    Err(reason)
}

pub(super) fn finish_worker_stop(events: &mpsc::Sender<Command>) -> bool {
    finish_worker_stop_with(&NativeRuntime, events)
}

fn finish_worker_stop_with(runtime: &impl Runtime, events: &mpsc::Sender<Command>) -> bool {
    let span = crate::logging::operation_span("snap_ocr", "stop");
    let _entered = span.enter();
    tracing::info!(event = "ocr_stop_started", "截图推理线程开始停止");
    match runtime.stop() {
        Ok(()) => {
            let _ = events.send(Command::WorkerStopped(span.clone()));
            true
        }
        Err(error) => {
            let _ = events.send(Command::WorkerStopFailed(span.clone(), error));
            false
        }
    }
}

trait Scene {
    fn directory(&self) -> &Path;
    fn recognize(
        &mut self,
        image: SnapshotImage,
        cancel: &AtomicBool,
    ) -> Result<Option<String>, ClientError>;
    fn snapshot_state(&mut self) -> Result<SnapshotState, ClientError>;
}

impl Scene for SharedXbergClient {
    fn directory(&self) -> &Path {
        SharedXbergClient::directory(self)
    }

    fn recognize(
        &mut self,
        image: SnapshotImage,
        cancel: &AtomicBool,
    ) -> Result<Option<String>, ClientError> {
        SharedXbergClient::recognize(self, image, cancel)
    }

    fn snapshot_state(&mut self) -> Result<SnapshotState, ClientError> {
        SharedXbergClient::snapshot_state(self)
    }
}

trait Runtime {
    type Client: Scene;
    type WorkLease;

    fn work_lease(&self) -> Result<Self::WorkLease, String>;

    fn configured(&self) -> Result<PathBuf, String>;
    fn validate(&self, directory: &Path, scene: &str) -> Result<(), String>;
    fn connect(&self, directory: &Path) -> Self::Client;
    fn keepalive(&self, directory: &Path) -> Result<Value, String>;
    fn stop(&self) -> Result<(), String>;
}

struct NativeRuntime;

impl Runtime for NativeRuntime {
    type Client = SharedXbergClient;
    type WorkLease = std::fs::File;

    fn work_lease(&self) -> Result<Self::WorkLease, String> {
        jchtools_foundation::xberg_settings::runtime_work_lease()
    }

    // 截图服务使用应用级 SQLite 保存的共享 Xberg 目录，不提供环境变量覆盖。
    fn configured(&self) -> Result<PathBuf, String> {
        crate::xberg_settings::required()
    }

    fn validate(&self, directory: &Path, scene: &str) -> Result<(), String> {
        crate::xberg_runtime::validate_assets(directory, scene)
    }

    fn connect(&self, directory: &Path) -> Self::Client {
        SharedXbergClient::connect(directory)
    }

    fn keepalive(&self, directory: &Path) -> Result<Value, String> {
        crate::xberg_runtime::request(
            directory,
            json!({"command":"keepalive"}),
            Duration::from_secs(15),
            &AtomicBool::new(false),
        )
    }

    fn stop(&self) -> Result<(), String> {
        stop_background_with_retry(|| crate::xberg_runtime::tray_background_control(true))
    }
}

/// 组件在位校验（XB-09：运行时只检查场景所需成员是否存在，不校验摘要）：
/// `xberg.exe` + `models/snapshot-ocr` 三个模型文件 + `onnxruntime.dll`。
pub(super) fn verify_component(dir: &Path) -> Result<(), LoadFailure> {
    let required = [
        dir.join("xberg.exe"),
        dir.join("models").join("snapshot-ocr").join("det.onnx"),
        dir.join("models").join("snapshot-ocr").join("rec.onnx"),
        dir.join("models")
            .join("snapshot-ocr")
            .join("dict")
            .join("dict.txt"),
        dir.join("onnxruntime.dll"),
    ];
    for path in &required {
        if !path.is_file() {
            return Err(LoadFailure::Failed(format!(
                "推理组件不完整：缺少 {}",
                path.strip_prefix(dir).unwrap_or(path).display()
            )));
        }
    }
    Ok(())
}

/// 共享运行时的缺失资产错误会附带用户提供的 Xberg 目录；服务提示不暴露该路径。
pub(super) fn redact_user_path(message: &str, directory: &Path) -> String {
    let path = directory.display().to_string();
    if path.is_empty() {
        message.to_owned()
    } else {
        message.replace(&path, "共享推理目录")
    }
}

const SNAP_ASSET_MANIFEST: &str = include_str!("../../../../resources/snap-ocr-assets.json");
const SNAP_FONT_MEMBER: &str = "fonts/NotoSansMonoCJKsc-Regular.otf";
const SNAP_FONT_LICENSE: &str = "fonts/LICENSE-noto-ofl.txt";

pub(super) fn verify_manifest_file(
    bytes: &[u8],
    size: u64,
    expected_sha256: &str,
    label: &str,
) -> Result<(), LoadFailure> {
    if bytes.len() as u64 != size {
        return Err(LoadFailure::Failed(format!("{label}大小校验失败")));
    }
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(LoadFailure::Failed(format!("{label}清单摘要无效")));
    }
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(LoadFailure::Failed(format!("{label}摘要校验失败")));
    }
    Ok(())
}

pub(super) fn verify_font_assets(_root: &Path) -> Result<(), LoadFailure> {
    verify_font_manifest(
        SNAP_ASSET_MANIFEST,
        crate::result_window::EMBEDDED_FONT,
        include_bytes!("../../../../resources/fonts/LICENSE-noto-ofl.txt"),
    )
}

fn verify_font_manifest(
    manifest: &str,
    font_bytes: &[u8],
    license_bytes: &[u8],
) -> Result<(), LoadFailure> {
    let manifest: Value = serde_json::from_str(manifest)
        .map_err(|_| LoadFailure::Failed("截图字体清单损坏".into()))?;
    let assets = manifest["assets"]
        .as_array()
        .ok_or_else(|| LoadFailure::Failed("截图字体清单缺少资产".into()))?;
    let font = assets
        .iter()
        .find(|asset| asset["id"] == "noto-sans-mono-cjk-sc")
        .ok_or_else(|| LoadFailure::Failed("截图字体清单缺少字体条目".into()))?;
    if font["license"]["license"] != "OFL-1.1"
        || font["license"]["component"].as_str().is_none()
        || font["license"]["source"].as_str().is_none()
    {
        return Err(LoadFailure::Failed("截图字体许可清单无效".into()));
    }
    let member = font["members"]
        .as_array()
        .and_then(|members| {
            members
                .iter()
                .find(|member| member["install_path"] == SNAP_FONT_MEMBER)
        })
        .ok_or_else(|| LoadFailure::Failed("截图字体清单缺少字体文件".into()))?;
    let size = member["size_bytes"]
        .as_u64()
        .ok_or_else(|| LoadFailure::Failed("截图字体大小清单无效".into()))?;
    let sha256 = member["sha256"]
        .as_str()
        .ok_or_else(|| LoadFailure::Failed("截图字体摘要清单无效".into()))?;
    verify_manifest_file(font_bytes, size, sha256, "截图字体")?;

    let license = assets
        .iter()
        .find(|asset| asset["id"] == "noto-cjk-ofl-license")
        .ok_or_else(|| LoadFailure::Failed("截图字体清单缺少许可文件".into()))?;
    if license["license"]["license"] != "OFL-1.1"
        || license["license"]["component"].as_str().is_none()
        || license["license"]["source"].as_str().is_none()
    {
        return Err(LoadFailure::Failed("截图字体许可条目无效".into()));
    }
    let _license_path = license["install_path"]
        .as_str()
        .filter(|path| *path == SNAP_FONT_LICENSE)
        .ok_or_else(|| LoadFailure::Failed("截图字体许可路径无效".into()))?;
    let license_size = license["size_bytes"]
        .as_u64()
        .ok_or_else(|| LoadFailure::Failed("截图字体许可大小清单无效".into()))?;
    let license_sha256 = license["sha256"]
        .as_str()
        .ok_or_else(|| LoadFailure::Failed("截图字体许可摘要清单无效".into()))?;
    verify_manifest_file(
        license_bytes,
        license_size,
        license_sha256,
        "截图字体许可文件",
    )
}

/// 连接共享 Xberg 客户端并完成预热（模型懒加载发生在首个识别请求，
/// 预热图触发加载后 `snapshot_state` 才会是 ready，O-13）。
fn start_inference<R: Runtime>(runtime: &R, root: &Path) -> Result<R::Client, LoadFailure> {
    jchtools_foundation::perf_span!("screenshot_model_initialize");
    verify_font_assets(root).map_err(|error| log_load_stage(error, "font_assets"))?;
    let component_dir = runtime
        .configured()
        .map_err(|error| log_load_stage(LoadFailure::NotConfigured(error), "configuration"))?;
    verify_component(&component_dir).map_err(|error| log_load_stage(error, "component_assets"))?;
    runtime
        .validate(&component_dir, "snapshot")
        .map_err(|error| {
            log_load_stage(
                LoadFailure::Failed(redact_user_path(&error, &component_dir)),
                "runtime_assets",
            )
        })?;
    let mut client = runtime.connect(&component_dir);
    warm_up(&mut client)?;
    Ok(client)
}

pub(super) fn log_load_stage(error: LoadFailure, stage: &'static str) -> LoadFailure {
    tracing::warn!(
        event = "ocr_load_stage_failed",
        stage,
        error_type = "asset_or_configuration",
        "截图模型加载阶段失败"
    );
    error
}

/// 预热失败的分类文案：优先用响应的结构化 `error_kind`（与 Xberg
/// `snapshot_ocr.rs` 的取值全集对齐：`asset_invalid` / `input_invalid` /
/// `no_text` / `cancelled` / `internal`，SNAP-15）——`asset_invalid` 是模型/
/// 资产加载失败（SNAP-05）；真实 Xberg 的错误文本是英文（如 "snapshot model
/// asset missing"），旧实现只按中文子串匹配必然落空。`kind` 缺失（旧版 Xberg
/// 或无 `error_kind` 的失败响应）时回退到既有「模型」子串启发式兼容。
pub(super) fn warm_up_failure(kind: Option<&str>, message: &str) -> String {
    match kind {
        Some("asset_invalid") => format!("推理模型加载失败：{message}"),
        // kind 缺失时回退中文「模型」子串启发式（兼容旧版 Xberg）。
        None if message.contains("模型") => format!("推理模型加载失败：{message}"),
        // 其余 kind 与不含「模型」的回退场景都按组件预热失败分类。
        Some(_) | None => format!("推理组件预热失败：{message}"),
    }
}

/// 预热：向常驻子进程发一张 1×1 白图，触发 Xberg 侧模型懒加载，并确认通道
/// 状态进入 ready（O-13 预热行为；无文字图片是成功响应）。
fn warm_up(client: &mut impl Scene) -> Result<(), LoadFailure> {
    jchtools_foundation::perf_span!("screenshot_model_prewarm");
    let started = Instant::now();
    tracing::debug!(event = "ocr_prewarm_started", "开始预热截图模型");
    let outcome = warm_up_inner(client);
    if outcome.is_ok() {
        tracing::info!(
            event = "ocr_prewarm_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            result = "ready",
            "截图模型预热完成"
        );
    } else {
        tracing::warn!(
            event = "ocr_prewarm_failed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            error_type = "prewarm",
            "截图模型预热失败"
        );
    }
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "screenshot_model_prewarm_done",
        result = if outcome.is_ok() { "ready" } else { "failed" },
        elapsed_ms = crate::logging::elapsed_ms(started),
        "截图模型预热终态"
    );
    outcome
}

fn warm_up_inner(client: &mut impl Scene) -> Result<(), LoadFailure> {
    let white = BgrImage::from_vec(1, 1, vec![255, 255, 255])
        .map_err(|_| LoadFailure::Failed("预热图像无效".into()))?;
    let png = white.png_bytes().map_err(LoadFailure::Failed)?;
    let cancel = AtomicBool::new(false);
    match client.recognize(SnapshotImage::encode(&png), &cancel) {
        Ok(_) => {}
        Err(ClientError::Backend { message, kind }) => {
            return Err(LoadFailure::Failed(warm_up_failure(
                kind.as_deref(),
                &message,
            )));
        }
        Err(error) => return Err(LoadFailure::Failed(error.to_string())),
    }
    match client.snapshot_state() {
        Ok(SnapshotState::Ready) => Ok(()),
        Ok(SnapshotState::Error(message)) => {
            Err(LoadFailure::Failed(format!("推理模型加载失败：{message}")))
        }
        Ok(state) => Err(LoadFailure::Failed(format!(
            "推理组件未进入就绪状态（{}）",
            state.as_str()
        ))),
        Err(error) => Err(LoadFailure::Failed(error.to_string())),
    }
}

/// ClientError → OcrError 分类映射。请求返回即已越过原请求终态边界；
/// 超时只降级截图模型状态并保留重试入口，不终止共享引擎或其他场景。
pub(super) fn ocr_error(error: ClientError) -> OcrError {
    match error {
        ClientError::Cancelled => OcrError::Cancelled,
        ClientError::Timeout => {
            OcrError::TimedOut("当前截图识别超时；共享引擎及其他功能保持运行".into())
        }
        error @ ClientError::ProcessExited(_) => OcrError::ProcessExited(error.to_string()),
        ClientError::Backend {
            message,
            kind: Some(kind),
        } if kind == "asset_invalid" => OcrError::ModelFailure(message),
        ClientError::Backend {
            message,
            kind: Some(kind),
        } if kind == "shared_runtime" => OcrError::Communication(message),
        ClientError::Backend {
            message,
            kind: Some(kind),
        } if kind == "scene_busy" => OcrError::Busy(message),
        ClientError::Io(message) => OcrError::Communication(message),
        error => OcrError::Backend(error.to_string()),
    }
}

/// 识别一张裁剪图：内存 PNG 编码后交给 Xberg 子进程，取回布局文本。
fn recognize<R: Runtime>(
    runtime: &R,
    client: &mut R::Client,
    image: &BgrImage,
    cancel: &AtomicBool,
) -> Result<Option<String>, OcrError> {
    let encode_started = Instant::now();
    tracing::debug!(event = "ocr_encode_started", "编码内存截图");
    let png = {
        jchtools_foundation::perf_span!("screenshot_ocr_png_encode");
        image.png_bytes()
    }
    .map_err(|error| {
        tracing::warn!(
            event = "ocr_encode_failed",
            error_type = "image_encode",
            elapsed_ms = crate::logging::elapsed_ms(encode_started),
            "内存截图编码失败"
        );
        OcrError::Backend(error)
    })?;
    tracing::debug!(
        event = "ocr_encode_completed",
        size_bytes = png.len(),
        elapsed_ms = crate::logging::elapsed_ms(encode_started),
        "内存截图编码完成"
    );
    let image = SnapshotImage::encode(&png);
    drop(png);
    // 框选、PNG 和 Base64 编码不占用引擎槽，期间 XB-21 可能已提交迁移。
    // 只在首次发送前刷新；发送后即使通信失败也不能据此认定未提交。
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(OcrError::Cancelled);
    }
    // 选目录到原请求终态期间排斥迁移；空闲客户端不持锁。
    let _lease = runtime.work_lease().map_err(|reason| {
        tracing::warn!(
            event = "ocr_infer_lease_failed",
            stage = "before_submit",
            error_type = "runtime_work_lease",
            "无法取得共享目录使用锁，截图未提交"
        );
        OcrError::Busy(reason)
    })?;
    let directory = runtime.configured().map_err(|reason| {
        tracing::warn!(
            event = "ocr_infer_directory_failed",
            stage = "before_submit",
            error_type = "not_configured",
            "提交截图前无法读取生效共享目录"
        );
        OcrError::Communication(reason)
    })?;
    if client.directory() != directory {
        tracing::info!(
            event = "ocr_infer_directory_changed",
            stage = "before_submit",
            "共享目录已切换，截图改用当前生效目录"
        );
        *client = runtime.connect(&directory);
    }
    match client.recognize(image, cancel) {
        Ok(Some(text)) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(text),
        Err(error) => Err(ocr_error(error)),
    }
}

/// 重载决策（S8-02）：探测结果为「引擎仍就绪」时免重预热直接复用；探测
/// 不可得（未配置/通信失败）或状态非就绪都走完整重载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReloadPlan {
    /// 引擎报告就绪：校验本服务字体后重建客户端，不重复预热模型。
    Reuse,
    /// 完整加载（资产校验 + 连接 + 预热，O-13）。
    Full,
}
pub(super) fn reload_plan(probe: Option<&Result<SnapshotState, ClientError>>) -> ReloadPlan {
    match probe {
        Some(Ok(SnapshotState::Ready)) => ReloadPlan::Reuse,
        Some(Ok(_) | Err(_)) | None => ReloadPlan::Full,
    }
}

#[cfg(test)]
pub(super) fn reuse_inference(
    root: &Path,
    component_dir: &Path,
) -> Result<SharedXbergClient, LoadFailure> {
    reuse_inference_with(&NativeRuntime, root, component_dir)
}

fn reuse_inference_with<R: Runtime>(
    runtime: &R,
    root: &Path,
    component_dir: &Path,
) -> Result<R::Client, LoadFailure> {
    verify_font_assets(root).map_err(|error| log_load_stage(error, "reuse_font_assets"))?;
    Ok(runtime.connect(component_dir))
}

pub(super) fn worker(
    root: &Path,
    receiver: &mpsc::Receiver<Work>,
    events: &mpsc::Sender<Command>,
    cancel: &AtomicBool,
) {
    worker_on(&NativeRuntime, root, receiver, events, cancel);
}

fn worker_on(
    runtime: &impl Runtime,
    root: &Path,
    receiver: &mpsc::Receiver<Work>,
    events: &mpsc::Sender<Command>,
    cancel: &AtomicBool,
) {
    worker_with(runtime, root, events, cancel, |paused| {
        // 退出预检期间等待工作指令，不让空闲心跳自动启动代理。
        if paused {
            receiver
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            receiver.recv_timeout(Duration::from_secs(3))
        }
    });
}

fn worker_with<R: Runtime>(
    runtime: &R,
    root: &Path,
    events: &mpsc::Sender<Command>,
    cancel: &AtomicBool,
    mut next: impl FnMut(bool) -> Result<Work, mpsc::RecvTimeoutError>,
) {
    let mut client: Option<R::Client> = None;
    let mut engine_pid = None;
    tracing::info!(event = "ocr_worker_started", "截图推理线程已启动");
    let mut verified_root = None;
    let mut keepalive_paused = false;
    loop {
        let work = match next(keepalive_paused) {
            Ok(work) => work,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let alive = (|| {
                    let component = runtime.configured().map_err(LoadFailure::NotConfigured)?;
                    if verified_root.as_ref() != Some(&component) {
                        runtime.validate(&component, "engine").map_err(|error| {
                            LoadFailure::Failed(redact_user_path(&error, &component))
                        })?;
                        verified_root = Some(component.clone());
                    }
                    runtime
                        .keepalive(&component)
                        .and_then(crate::xberg_runtime::checked)
                        .and_then(|status| {
                            status["jchtools_xberg_pid"]
                                .as_u64()
                                .and_then(|pid| u32::try_from(pid).ok())
                                .filter(|pid| *pid != 0)
                                .ok_or_else(|| "共享引擎保活未确认推理进程".into())
                        })
                        .map_err(LoadFailure::Failed)
                })();
                match alive {
                    Ok(pid) => {
                        // S8-04：保活只比较 jchtools_xberg_pid——broker 的 keepalive
                        // 响应（crates/xberg/src/xberg_runtime_windows.rs）仅含 jchtools_xberg_pid
                        // 与 broker 协议字段，没有引擎启动时间或代次编号；Windows 的
                        // PID 复用因此可能掩盖引擎代次变化、漏一次重建预热（后果
                        // 有限：下一次识别因模型未热而变慢）。补齐需要 Xberg/broker
                        // 侧在响应中暴露引擎启动时间或代次，属跨模块配合项，本轮
                        // 不强行实现：以本注释说明边界与后果（SNAP2TEXT 附录 C
                        // 「后台生命周期」不受影响，模型常驻语义由引擎侧保证）。
                        if Some(pid) == engine_pid {
                            continue;
                        }
                        engine_pid = Some(pid);
                        tracing::info!(
                            event = "ocr_engine_changed",
                            peer_pid = pid,
                            "共享引擎实例变化，重新探测模型"
                        );
                        Work::Load(tracing::Span::current())
                    }
                    Err(failure) => {
                        tracing::warn!(
                            event = "ocr_keepalive_failed",
                            error_type = match &failure {
                                LoadFailure::NotConfigured(_) => "not_configured",
                                LoadFailure::Failed(_) => "runtime_unavailable",
                            },
                            "共享引擎保活失败，模型降级"
                        );
                        client.take();
                        engine_pid = None;
                        let _ = events.send(Command::ModelLoaded(Err(failure)));
                        continue;
                    }
                }
            }
        };
        match work {
            Work::PauseKeepalive => keepalive_paused = true,
            Work::ResumeKeepalive => keepalive_paused = false,
            Work::Load(parent_span) => {
                let _parent_entered = parent_span.enter();
                let span = crate::logging::operation_span("snap_ocr", "load");
                let _entered = span.enter();
                jchtools_foundation::perf_span!("screenshot_model_load");
                let started = Instant::now();
                tracing::debug!(event = "ocr_load_started", "开始加载或复用截图模型");
                // 重试入口（O-13）与取消恢复共用。共享引擎为协作取消（XB-14）：
                // 取消不再终止引擎、模型仍常驻，先探测 snapshot 状态；仍就绪则
                // 免完整重预热直接复用（S8-02——旧实现无条件重载预热是直连子
                // 进程时代「取消即杀进程」的遗留语义），探测不可用或非就绪才走
                // 完整加载（校验 + 连接 + 预热）。
                let probe = runtime.configured().ok().map(|dir| {
                    let mut probe_client = runtime.connect(&dir);
                    probe_client.snapshot_state()
                });
                match reload_plan(probe.as_ref()) {
                    ReloadPlan::Reuse => {
                        tracing::debug!(
                            event = "ocr_reload_selected",
                            result = "reuse",
                            "复用已就绪截图模型"
                        );
                        // 探测刚确认已配置；此处失败只可能是竞态，按未配置报错
                        // 走 O-13 的初始化入口。
                        match runtime.configured() {
                            Ok(dir) => {
                                let outcome = reuse_inference_with(runtime, root, &dir);
                                let status = outcome.as_ref().map(|_| ()).map_err(Clone::clone);
                                log_load_outcome(&status, started, "reuse");
                                client = outcome.ok();
                                let _ = events.send(Command::ModelLoaded(status));
                            }
                            Err(reason) => {
                                tracing::warn!(
                                    event = "ocr_load_failed",
                                    stage = "reuse_config",
                                    error_type = "not_configured",
                                    elapsed_ms = crate::logging::elapsed_ms(started),
                                    "截图模型复用配置不可用"
                                );
                                client.take();
                                let _ = events.send(Command::ModelLoaded(Err(
                                    LoadFailure::NotConfigured(reason),
                                )));
                            }
                        }
                    }
                    ReloadPlan::Full => {
                        tracing::debug!(
                            event = "ocr_reload_selected",
                            result = "full",
                            "完整加载并预热截图模型"
                        );
                        client.take();
                        let outcome = start_inference(runtime, root);
                        let status = outcome.as_ref().map(|_| ()).map_err(Clone::clone);
                        log_load_outcome(&status, started, "full");
                        client = outcome.ok();
                        let _ = events.send(Command::ModelLoaded(status));
                    }
                }
            }
            Work::Recognize(image, work, context) => {
                let span = context.dequeue();
                let _entered = span.enter();
                jchtools_foundation::perf_span!("screenshot_ocr_process");
                let started = Instant::now();
                tracing::info!(event = "ocr_infer_started", "开始截图识别");
                let outcome = if let Some(model) = client.as_mut() {
                    recognize(runtime, model, &image, cancel)
                } else {
                    Err(OcrError::Backend("模型未就绪".into()))
                };
                match &outcome {
                    Ok(text) => tracing::info!(
                        event = "ocr_infer_completed",
                        result = if text.is_some() { "success" } else { "empty" },
                        text_bytes = text.as_ref().map_or(0, String::len),
                        elapsed_ms = crate::logging::elapsed_ms(started),
                        "截图识别完成"
                    ),
                    Err(error) => tracing::warn!(
                        event = "ocr_infer_failed",
                        error_type = error.diagnostic_kind(),
                        elapsed_ms = crate::logging::elapsed_ms(started),
                        "截图识别未成功"
                    ),
                }
                match &outcome {
                    // XB-17：终态只重置本场景客户端，不结束共享引擎。
                    // 未确认结束的任务仍由代理占用本场景，防止重复提交。
                    Err(
                        OcrError::Cancelled
                        | OcrError::TimedOut(_)
                        | OcrError::ProcessExited(_)
                        | OcrError::Communication(_)
                        | OcrError::ModelFailure(_),
                    ) => {
                        drop(client.take());
                    }
                    Ok(_) | Err(OcrError::Backend(_) | OcrError::Busy(_)) => {}
                }
                let _ = events.send(Command::OcrFinished(outcome, work));
            }
            Work::StopAfterUpdateHandoff => {
                // 同安装共享代理已确认空闲并实际退出，不再向共用管道发停止请求。
                drop(client.take());
                let span = crate::logging::operation_span("snap_ocr", "stop");
                let _ = events.send(Command::WorkerStopped(span));
                break;
            }
            Work::Stop => {
                drop(client.take());
                // 其他服务已经安全退出，截图请求也已到达终态。
                if finish_worker_stop_with(runtime, events) {
                    break;
                }
            }
        }
    }
    tracing::info!(event = "ocr_worker_stopped", "截图推理线程已停止");
}

pub(super) fn log_load_outcome(
    outcome: &Result<(), LoadFailure>,
    started: Instant,
    mode: &'static str,
) {
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "screenshot_model_load_done",
        mode,
        result = match outcome {
            Ok(()) => "ready",
            Err(LoadFailure::NotConfigured(_)) => "not_configured",
            Err(LoadFailure::Failed(_)) => "failed",
        },
        elapsed_ms = crate::logging::elapsed_ms(started),
        "截图模型加载终态"
    );
    match outcome {
        Ok(()) => tracing::info!(
            event = "ocr_load_completed",
            mode,
            elapsed_ms = crate::logging::elapsed_ms(started),
            result = "ready",
            "截图模型就绪"
        ),
        Err(failure) => tracing::warn!(
            event = "ocr_load_failed",
            mode,
            error_type = match failure {
                LoadFailure::NotConfigured(_) => "not_configured",
                LoadFailure::Failed(_) => "load_failed",
            },
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图模型加载失败"
        ),
    }
}

#[cfg(test)]
pub(super) fn unconfigured_test_worker(
    root: &Path,
    work: &mpsc::Receiver<Work>,
    commands: &mpsc::Sender<Command>,
    cancel: &AtomicBool,
) {
    tests::run_unconfigured_worker(root, work, commands, cancel);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;

    #[derive(Default)]
    struct Engine {
        directory: PathBuf,
        migrated: RefCell<Option<PathBuf>>,
        switching: Cell<bool>,
        leased: Cell<bool>,
        selection_leases: RefCell<Vec<bool>>,
        submission_leases: RefCell<Vec<bool>>,
        destinations: RefCell<Vec<PathBuf>>,
        states: RefCell<VecDeque<Result<SnapshotState, ClientError>>>,
        inference: RefCell<VecDeque<Result<Option<String>, ClientError>>>,
        heartbeat: RefCell<VecDeque<Result<Value, String>>>,
        checks: RefCell<Vec<String>>,
        validation_error: Option<String>,
        missing_after: Option<usize>,
        reads: Cell<usize>,
        pixels: RefCell<Vec<(Vec<u8>, bool)>>,
        stops: RefCell<VecDeque<Result<(), String>>>,
    }

    struct Peer<'a>(&'a Engine, PathBuf);

    impl Scene for Peer<'_> {
        fn directory(&self) -> &Path {
            &self.1
        }

        fn recognize(
            &mut self,
            image: SnapshotImage,
            cancel: &AtomicBool,
        ) -> Result<Option<String>, ClientError> {
            self.0.destinations.borrow_mut().push(self.1.clone());
            self.0.submission_leases.borrow_mut().push(self.0.leased.get());
            let png = image.decode().expect("引擎应收到有效的 Base64");
            let pixels = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
                .expect("引擎应收到可解码的 PNG")
                .into_rgb8();
            self.0
                .pixels
                .borrow_mut()
                .push((pixels.into_raw(), cancel.load(Ordering::Acquire)));
            self.0
                .inference
                .borrow_mut()
                .pop_front()
                .expect("内存端响应不足")
        }

        fn snapshot_state(&mut self) -> Result<SnapshotState, ClientError> {
            self.0
                .states
                .borrow_mut()
                .pop_front()
                .expect("缺少模型状态响应")
        }
    }

    struct WorkLease<'a>(&'a Cell<bool>);

    impl Drop for WorkLease<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    impl<'a> Runtime for &'a Engine {
        type Client = Peer<'a>;
        type WorkLease = WorkLease<'a>;

        fn work_lease(&self) -> Result<Self::WorkLease, String> {
            if self.switching.get() {
                return Err("正在切换目录".into());
            }
            assert!(!self.leased.replace(true));
            Ok(WorkLease(&self.leased))
        }

        fn configured(&self) -> Result<PathBuf, String> {
            self.selection_leases.borrow_mut().push(self.leased.get());
            let reads = self.reads.get();
            self.reads.set(reads + 1);
            if self.missing_after.is_some_and(|n| reads >= n) {
                return Err("未配置共享引擎".into());
            }
            Ok(self.migrated.borrow().as_ref().unwrap_or(&self.directory).clone())
        }

        fn validate(&self, _: &Path, scene: &str) -> Result<(), String> {
            self.checks.borrow_mut().push(scene.into());
            self.validation_error.clone().map_or(Ok(()), Err)
        }

        fn connect(&self, directory: &Path) -> Self::Client {
            Peer(self, directory.to_owned())
        }

        fn keepalive(&self, _: &Path) -> Result<Value, String> {
            self.heartbeat
                .borrow_mut()
                .pop_front()
                .expect("缺少心跳响应")
        }

        fn stop(&self) -> Result<(), String> {
            self.stops.borrow_mut().pop_front().expect("缺少停止响应")
        }
    }

    pub(super) fn run_unconfigured_worker(
        root: &Path,
        work: &mpsc::Receiver<Work>,
        commands: &mpsc::Sender<Command>,
        cancel: &AtomicBool,
    ) {
        let unavailable = Engine {
            missing_after: Some(0),
            ..Engine::default()
        };
        worker_on(&&unavailable, root, work, commands, cancel);
    }

    fn model_files(dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir.join("models/snapshot-ocr/dict"))?;
        for name in [
            "xberg.exe",
            "onnxruntime.dll",
            "models/snapshot-ocr/det.onnx",
            "models/snapshot-ocr/rec.onnx",
            "models/snapshot-ocr/dict/dict.txt",
        ] {
            std::fs::write(dir.join(name), b"")?;
        }
        Ok(())
    }

    fn image_work() -> Work {
        Work::Recognize(
            BgrImage::from_vec(1, 1, vec![17, 43, 91]).unwrap(),
            (-640, 20, 180, 140),
            super::super::QueuedTaskSpan::new(tracing::Span::none(), "ocr_worker"),
        )
    }

    fn process(
        engine: &Engine,
        work: impl IntoIterator<Item = Result<Work, mpsc::RecvTimeoutError>>,
    ) -> Vec<Command> {
        let (send, receive) = mpsc::channel();
        let mut work = work.into_iter();
        worker_with(
            &engine,
            &engine.directory,
            &send,
            &AtomicBool::new(false),
            |_| {
                work.next()
                    .unwrap_or(Err(mpsc::RecvTimeoutError::Disconnected))
            },
        );
        receive.try_iter().collect()
    }

    #[test]
    fn migration_before_heartbeat_routes_first_capture_once_even_on_transport_failure(
    ) -> std::io::Result<()> {
        let old = tempfile::tempdir()?;
        let new = tempfile::tempdir()?;
        model_files(old.path())?;
        model_files(new.path())?;
        let engine = Engine {
            directory: old.path().to_owned(),
            states: RefCell::new(VecDeque::from([
                Ok(SnapshotState::Uninitialized),
                Ok(SnapshotState::Ready),
            ])),
            inference: RefCell::new(VecDeque::from([
                Ok(None),
                Err(ClientError::Io("提交后断开".into())),
            ])),
            ..Engine::default()
        };
        let work = [Ok(Work::Load(tracing::Span::none())), Ok(image_work())];
        let events = process(&engine, work.into_iter().inspect(|work| {
            if matches!(work, Ok(Work::Recognize(..))) {
                engine.migrated.replace(Some(new.path().to_owned()));
            }
        }));
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Err(OcrError::Communication(reason)), _),
        ] if reason == "提交后断开"));
        assert_eq!(*engine.destinations.borrow(), [old.path(), new.path()]);
        assert_eq!(engine.pixels.borrow()[1].0, [91, 43, 17]);
        Ok(())
    }

    #[test]
    fn switch_blocks_capture_without_submission_and_lease_ends_before_idle() {
        let engine = Engine {
            states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
            inference: RefCell::new(VecDeque::from([
                Ok(Some("成功".into())),
                Err(ClientError::Timeout),
            ])),
            ..Engine::default()
        };
        let work = [
            Ok(Work::Load(tracing::Span::none())),
            Ok(image_work()),
            Ok(image_work()),
            Ok(image_work()),
            Ok(Work::PauseKeepalive),
        ];
        let events = process(&engine, work.into_iter().enumerate().map(|(index, item)| {
            assert!(!engine.leased.get(), "等待下次工作时不得阻塞迁移");
            engine.switching.set(index == 1);
            if index == 1 {
                engine.selection_leases.borrow_mut().clear();
            }
            item
        }));
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Err(OcrError::Busy(reason)), _),
            Command::OcrFinished(Ok(Some(text)), _),
            Command::OcrFinished(Err(OcrError::TimedOut(_)), _),
        ] if reason == "正在切换目录" && text == "成功"));
        assert_eq!(*engine.selection_leases.borrow(), [true, true]);
        assert_eq!(*engine.submission_leases.borrow(), [true, true]);
    }

    #[test]
    fn missing_configuration_before_capture_never_falls_back_to_warm_client() {
        let engine = Engine {
            missing_after: Some(2),
            states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
            inference: RefCell::new(VecDeque::from([Ok(Some("旧目录".into()))])),
            ..Engine::default()
        };
        let events = process(&engine, [Ok(Work::Load(tracing::Span::none())), Ok(image_work())]);
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Err(OcrError::Communication(_)), _),
        ]));
        assert!(engine.destinations.borrow().is_empty());
    }

    #[test]
    fn full_load_prewarms_then_preserves_nonempty_layout_and_suppresses_blank_text(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        model_files(dir.path())?;
        let engine = Engine {
            directory: dir.path().to_path_buf(),
            states: RefCell::new(VecDeque::from([
                Ok(SnapshotState::Uninitialized),
                Ok(SnapshotState::Ready),
            ])),
            inference: RefCell::new(VecDeque::from([
                Ok(None),
                Ok(Some(" \n\t".into())),
                Ok(Some("标题\n第二行".into())),
            ])),
            ..Engine::default()
        };
        let events = process(
            &engine,
            [
                Ok(Work::Load(tracing::Span::none())),
                Ok(image_work()),
                Ok(image_work()),
                Ok(Work::StopAfterUpdateHandoff),
            ],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Ok(None), (-640, 20, 180, 140)),
            Command::OcrFinished(Ok(Some(text)), (-640, 20, 180, 140)),
            Command::WorkerStopped(_),
        ] if text == "标题\n第二行"));
        assert_eq!(
            *engine.pixels.borrow(),
            [
                (vec![255, 255, 255], false),
                (vec![91, 43, 17], false),
                (vec![91, 43, 17], false)
            ]
        );
        Ok(())
    }

    #[test]
    fn stop_confirmation_requires_explicit_nonrunning_status_and_retries_only_until_confirmed() {
        let mut responses = VecDeque::from([
            Ok(json!({"ok":true})),
            Ok(json!({"ok":true,"running":false})),
        ]);
        let mut waits = Vec::new();
        assert_eq!(
            stop_background_retrying(|| responses.pop_front().unwrap(), |wait| waits.push(wait)),
            Ok(())
        );
        assert!(responses.is_empty());
        assert_eq!(waits, [Duration::from_millis(200)]);
        let mut calls = 0;
        let mut waits = 0;
        let result = stop_background_retrying(
            || {
                calls += 1;
                Ok(json!({"ok":true,"running":true}))
            },
            |_| waits += 1,
        );
        assert_eq!(result.unwrap_err(), "无法确认代理进程已经退出");
        assert_eq!(calls, WORKER_STOP_ATTEMPTS);
        assert_eq!(waits, WORKER_STOP_ATTEMPTS - 1);
    }

    #[test]
    fn image_encoding_error_does_not_send_malformed_data_or_drop_ready_model() {
        let engine = Engine {
            states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
            inference: RefCell::new(VecDeque::from([Ok(Some("恢复识别".into()))])),
            ..Engine::default()
        };
        let invalid = Work::Recognize(
            BgrImage::from_vec(0, 1, vec![]).unwrap(),
            (0, 0, 10, 10),
            super::super::QueuedTaskSpan::new(tracing::Span::none(), "ocr_worker"),
        );
        let events = process(
            &engine,
            [
                Ok(Work::Load(tracing::Span::none())),
                Ok(invalid),
                Ok(image_work()),
            ],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())), Command::OcrFinished(Err(OcrError::Backend(error)), (0, 0, 10, 10)),
            Command::OcrFinished(Ok(Some(text)), _),
        ] if error.contains("PNG") && text == "恢复识别"));
        assert_eq!(engine.pixels.borrow().len(), 1);
    }

    #[test]
    fn inference_diagnostics_identify_failure_kind_but_never_include_recognized_text() {
        let engine = Engine {
            states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
            inference: RefCell::new(VecDeque::from([
                Ok(Some("不应写入日志的识别内容".into())),
                Ok(None),
                Err(ClientError::Backend {
                    message: "模型文件已损坏".into(),
                    kind: Some("asset_invalid".into()),
                }),
            ])),
            ..Engine::default()
        };
        let (events, logs) = crate::service::record_test_logs(|| {
            process(
                &engine,
                [
                    Ok(Work::Load(tracing::Span::none())),
                    Ok(image_work()),
                    Ok(image_work()),
                    Ok(image_work()),
                ],
            )
        });
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Ok(Some(text)), _),
            Command::OcrFinished(Ok(None), _),
            Command::OcrFinished(Err(OcrError::ModelFailure(reason)), _),
        ] if text == "不应写入日志的识别内容" && reason == "模型文件已损坏"));
        assert!(logs.iter().any(|fields| fields
            .get("error_type")
            .is_some_and(|kind| kind == "asset_invalid")));
        assert!(logs
            .iter()
            .any(|fields| fields.get("result").is_some_and(|result| result == "empty")));
        assert!(!logs
            .iter()
            .flat_map(std::collections::BTreeMap::values)
            .any(|value| value.contains("不应写入日志的识别内容")));
    }

    #[test]
    fn unavailable_runtime_assets_prevent_keepalive_and_redact_model_path() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine {
            directory: dir.path().to_path_buf(),
            validation_error: Some(format!("{} 已移除", dir.path().display())),
            ..Engine::default()
        };
        let events = process(
            &engine,
            [Err(mpsc::RecvTimeoutError::Timeout), Ok(image_work())],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Err(LoadFailure::Failed(error))),
            Command::OcrFinished(Err(OcrError::Backend(unavailable)), _),
        ] if error == "共享推理目录 已移除" && unavailable == "模型未就绪"));
        Ok(())
    }

    #[test]
    fn cancellation_discards_client_but_a_single_backend_failure_does_not() {
        let engine = Engine {
            states: RefCell::new(VecDeque::from([
                Ok(SnapshotState::Ready),
                Ok(SnapshotState::Ready),
            ])),
            inference: RefCell::new(VecDeque::from([
                Err(ClientError::Backend {
                    message: "本次失败".into(),
                    kind: None,
                }),
                Err(ClientError::Cancelled),
                Ok(Some("重新识别".into())),
            ])),
            ..Engine::default()
        };
        let events = process(
            &engine,
            [
                Ok(Work::Load(tracing::Span::none())),
                Ok(image_work()),
                Ok(image_work()),
                Ok(image_work()),
                Ok(Work::Load(tracing::Span::none())),
                Ok(image_work()),
            ],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Err(OcrError::Backend(error)), _),
            Command::OcrFinished(Err(OcrError::Cancelled), _),
            Command::OcrFinished(Err(OcrError::Backend(unavailable)), _),
            Command::ModelLoaded(Ok(())),
            Command::OcrFinished(Ok(Some(text)), _),
        ] if error == "本次失败" && unavailable == "模型未就绪" && text == "重新识别"));
    }

    #[test]
    fn heartbeat_success_without_live_engine_identity_must_not_restore_ready_state() {
        for response in [
            json!({"ok":true}),
            json!({"ok":true,"jchtools_xberg_pid":0}),
            json!({"ok":false,"jchtools_xberg_pid":42,"error":"共享引擎拒绝保活"}),
        ] {
            let reason = if response["ok"] == false {
                "拒绝保活"
            } else {
                "未确认推理进程"
            };
            let engine = Engine {
                states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
                heartbeat: RefCell::new(VecDeque::from([Ok(response)])),
                ..Engine::default()
            };
            let events = process(
                &engine,
                [
                    Ok(Work::Load(tracing::Span::none())),
                    Err(mpsc::RecvTimeoutError::Timeout),
                    Ok(image_work()),
                ],
            );
            assert!(matches!(events.as_slice(), [
                Command::ModelLoaded(Ok(())),
                Command::ModelLoaded(Err(LoadFailure::Failed(error))),
                Command::OcrFinished(Err(OcrError::Backend(unavailable)), _),
            ] if error.contains(reason) && unavailable == "模型未就绪"));
        }
    }

    #[test]
    fn heartbeat_same_pid_reuses_ready_model_but_failure_revokes_it() {
        let engine = Engine {
            heartbeat: RefCell::new(VecDeque::from([
                Ok(json!({"ok":true,"jchtools_xberg_pid":42})),
                Ok(json!({"ok":true,"jchtools_xberg_pid":42})),
                Err("引擎无响应".into()),
                Ok(json!({"ok":true,"jchtools_xberg_pid":42})),
            ])),
            states: RefCell::new(VecDeque::from([
                Ok(SnapshotState::Ready),
                Ok(SnapshotState::Ready),
            ])),
            ..Engine::default()
        };
        let timeout = || Err(mpsc::RecvTimeoutError::Timeout);
        let events = process(
            &engine,
            [timeout(), timeout(), timeout(), Ok(image_work()), timeout()],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Ok(())),
            Command::ModelLoaded(Err(LoadFailure::Failed(reason))),
            Command::OcrFinished(Err(OcrError::Backend(unavailable)), _),
            Command::ModelLoaded(Ok(())),
        ] if reason == "引擎无响应" && unavailable == "模型未就绪"));
        assert_eq!(engine.checks.borrow().as_slice(), ["engine"]);
    }

    #[test]
    fn vanished_configuration_after_probe_is_not_reported_ready() {
        let engine = Engine {
            missing_after: Some(1),
            states: RefCell::new(VecDeque::from([Ok(SnapshotState::Ready)])),
            ..Engine::default()
        };
        let events = process(
            &engine,
            [
                Ok(Work::Load(tracing::Span::none())),
                Err(mpsc::RecvTimeoutError::Timeout),
                Ok(image_work()),
            ],
        );
        assert!(matches!(events.as_slice(), [
            Command::ModelLoaded(Err(LoadFailure::NotConfigured(load))),
            Command::ModelLoaded(Err(LoadFailure::NotConfigured(keepalive))),
            Command::OcrFinished(Err(OcrError::Backend(unavailable)), _),
        ] if load == keepalive && unavailable == "模型未就绪"));
    }

    #[test]
    fn worker_failed_stop_stays_available_until_stop_can_be_confirmed() {
        let engine = Engine {
            stops: RefCell::new(VecDeque::from([Err("代理仍在处理任务".into()), Ok(())])),
            ..Engine::default()
        };
        let events = process(
            &engine,
            [
                Ok(Work::PauseKeepalive),
                Ok(Work::Stop),
                Ok(Work::ResumeKeepalive),
                Ok(Work::Stop),
            ],
        );
        assert!(matches!(events.as_slice(), [
            Command::WorkerStopFailed(_, reason),
            Command::WorkerStopped(_),
        ] if reason == "代理仍在处理任务"));
    }

    #[test]
    fn warmup_diagnostics_do_not_leak_backend_asset_path() {
        let engine = Engine {
            inference: RefCell::new(VecDeque::from([Err(ClientError::Backend {
                message: "模型加载失败：私人目录/model.onnx".into(),
                kind: Some("asset_invalid".into()),
            })])),
            ..Engine::default()
        };
        let (result, logs) = crate::service::record_test_logs(|| warm_up(&mut Peer(&engine, PathBuf::new())));
        assert!(
            matches!(result, Err(LoadFailure::Failed(message)) if message.contains("推理模型加载失败"))
        );
        assert!(logs.iter().any(|fields| fields
            .get("event")
            .is_some_and(|event| event == "ocr_prewarm_failed")));
        assert!(!logs
            .iter()
            .flat_map(std::collections::BTreeMap::values)
            .any(|value| value.contains("私人目录")));
    }

    #[test]
    fn warmup_requires_ready_state_even_when_inference_returns_no_text() {
        for (state, reason) in [
            (Ok(SnapshotState::Loading), "loading"),
            (Ok(SnapshotState::Error("模型损坏".into())), "模型损坏"),
            (Err(ClientError::Io("通道关闭".into())), "通道关闭"),
        ] {
            let engine = Engine {
                states: RefCell::new(VecDeque::from([state])),
                inference: RefCell::new(VecDeque::from([Ok(None)])),
                ..Engine::default()
            };
            let error = warm_up(&mut Peer(&engine, PathBuf::new())).unwrap_err();
            assert!(matches!(error, LoadFailure::Failed(message) if message.contains(reason)));
        }
        for (error, reason) in [
            (
                ClientError::Backend {
                    message: "asset missing".into(),
                    kind: Some("asset_invalid".into()),
                },
                "推理模型加载失败",
            ),
            (ClientError::Timeout, "超时"),
        ] {
            let engine = Engine {
                inference: RefCell::new(VecDeque::from([Err(error)])),
                ..Engine::default()
            };
            assert!(matches!(
                warm_up(&mut Peer(&engine, PathBuf::new())),
                Err(LoadFailure::Failed(message)) if message.contains(reason)
            ));
        }
    }

    #[test]
    fn real_runtime_asset_check_rejects_same_named_directory_before_model_start(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest: Value =
            serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
                .unwrap();
        for member in manifest["xberg"]["members"].as_array().unwrap() {
            let name = member["path"].as_str().unwrap();
            if name != "LICENSE" {
                let path = dir.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(path, b"")?;
            }
        }
        let license = dir.path().join("LICENSE");
        std::fs::create_dir(&license)?;
        // OCR 自身的成员齐全仍不够，公共运行时许可必须是文件。
        assert!(verify_component(dir.path()).is_ok());
        let failed = NativeRuntime.validate(dir.path(), "snapshot").unwrap_err();
        assert!(failed.contains("资产 LICENSE 缺失"));
        std::fs::remove_dir(&license)?;
        std::fs::write(license, b"local test fixture")?;
        assert_eq!(NativeRuntime.validate(dir.path(), "snapshot"), Ok(()));
        Ok(())
    }

    #[test]
    fn invalid_assets_do_not_reach_engine_and_do_not_expose_local_path() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine {
            directory: dir.path().to_path_buf(),
            validation_error: Some(format!("{}：错误模型版本", dir.path().display())),
            ..Engine::default()
        };
        let Err(LoadFailure::Failed(error)) = start_inference(&&engine, dir.path()) else {
            panic!("缺少文件时不得连接");
        };
        assert!(error.contains("xberg.exe"));
        model_files(dir.path())?;
        let Err(LoadFailure::Failed(error)) = start_inference(&&engine, dir.path()) else {
            panic!("版本无效时不得连接");
        };
        assert_eq!(error, "共享推理目录：错误模型版本");
        let missing = Engine {
            missing_after: Some(0),
            ..engine
        };
        assert!(matches!(
            start_inference(&&missing, dir.path()),
            Err(LoadFailure::NotConfigured(_))
        ));
        Ok(())
    }

    #[test]
    fn malformed_manifest_never_authorizes_font_or_license() {
        let font = b"font";
        let license = b"license";
        let metadata = json!({"license": "OFL-1.1", "component": "Noto", "source": "upstream"});
        let mut manifest = json!({"assets": [
            {"id": "noto-sans-mono-cjk-sc", "license": metadata, "members": [
                {"install_path": SNAP_FONT_MEMBER, "size_bytes": font.len(), "sha256": hex::encode(Sha256::digest(font))}
            ]},
            {"id": "noto-cjk-ofl-license", "install_path": SNAP_FONT_LICENSE, "license": metadata,
                "size_bytes": license.len(), "sha256": hex::encode(Sha256::digest(license))}
        ]});
        assert!(verify_font_manifest(&manifest.to_string(), font, license).is_ok());
        for (pointer, reason) in [
            ("/assets", "缺少资产"),
            ("/assets/0/id", "缺少字体条目"),
            ("/assets/0/license/component", "字体许可清单无效"),
            ("/assets/0/members/0/install_path", "缺少字体文件"),
            ("/assets/0/members/0/size_bytes", "字体大小清单无效"),
            ("/assets/0/members/0/sha256", "字体摘要清单无效"),
            ("/assets/1/id", "缺少许可文件"),
            ("/assets/1/license/source", "许可条目无效"),
            ("/assets/1/install_path", "许可路径无效"),
            ("/assets/1/size_bytes", "许可大小清单无效"),
            ("/assets/1/sha256", "许可摘要清单无效"),
        ] {
            let previous = std::mem::take(manifest.pointer_mut(pointer).unwrap());
            assert!(
                matches!(verify_font_manifest(&manifest.to_string(), font, license),
                Err(LoadFailure::Failed(message)) if message.contains(reason))
            );
            *manifest.pointer_mut(pointer).unwrap() = previous;
        }
        assert!(matches!(verify_font_manifest("{", font, license),
            Err(LoadFailure::Failed(message)) if message.contains("清单损坏")));
    }
}
