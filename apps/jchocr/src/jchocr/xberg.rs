use base64::Engine as _;
use jchtools_xberg::xberg_runtime::{self, CliRequestError};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::cancel;
use super::cli::{local_bytes, Failure, Input};
use super::download::fetch_image;

pub(super) fn selected_xberg_with(
    effective: Result<Option<PathBuf>, String>,
    validate: impl FnOnce(&PathBuf) -> Result<(), String>,
) -> Result<PathBuf, Failure> {
    let root = effective
        .map_err(|error| {
            Failure::new(
                1,
                "runtime",
                format!("读取秒启工具箱的 Xberg 设置失败：{error}"),
            )
            .at("engine_selection", "settings_read_failed")
        })?
        .ok_or_else(|| {
            Failure::new(
                3,
                "xberg",
                "未找到 OCR 引擎 Xberg。请在秒启工具箱的「设置」中检查状态，必要时用安装包修复。",
            )
            .at("engine_selection", "engine_missing")
        })?;
    if !root.is_absolute() {
        return Err(Failure::new(
            3,
            "xberg",
            "Xberg 目录无效。请在秒启工具箱的「设置」中检查引擎目录。",
        )
        .at("engine_selection", "invalid_directory"));
    }
    validate(&root).map_err(|error| {
        Failure::new(
            3,
            "xberg",
            format!(
                "{error}。请在秒启工具箱的「设置」中检查 Xberg 状态，并用安装包修复截图识别组件。"
            ),
        )
        .at("asset_validation", "snapshot_assets_unavailable")
    })?;
    Ok(root)
}

pub(super) fn selected_xberg(effective: Result<Option<PathBuf>, String>) -> Result<PathBuf, Failure> {
    selected_xberg_with(effective, |root| xberg_runtime::validate_assets(root, "snapshot"))
}

#[cfg(windows)]
pub(super) trait BackgroundChild {
    fn id(&self) -> u32;
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;
}

#[cfg(windows)]
impl BackgroundChild for std::process::Child {
    fn id(&self) -> u32 {
        self.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }
}

#[cfg(windows)]
type SpawnWorker<'a, Child> = dyn FnMut(&Path) -> std::io::Result<Child> + 'a;

#[cfg(windows)]
pub(super) struct BackgroundHooks<'a, Child> {
    pub(super) exiting: &'a mut dyn FnMut() -> Result<bool, String>,
    pub(super) resume: &'a mut dyn FnMut() -> Result<(), String>,
    pub(super) lease: &'a mut dyn FnMut(Duration) -> Result<std::fs::File, String>,
    pub(super) worker: &'a mut dyn FnMut() -> Result<PathBuf, String>,
    pub(super) spawn: &'a mut SpawnWorker<'a, Child>,
}

#[cfg(windows)]
pub(super) fn ensure_background_with<Child: BackgroundChild>(
    hooks: BackgroundHooks<'_, Child>,
    mut now: impl FnMut() -> std::time::Instant,
    cancelled: &AtomicBool,
) -> Result<Option<std::fs::File>, Failure> {
    const STAGE: &str = "background_start";
    cancel::check(cancelled, STAGE)?;
    if (hooks.exiting)().map_err(|error| Failure::new(1, "runtime", error))? {
        return Err(Failure::new(
            1,
            "runtime",
            "秒启工具箱正在退出，请等待退出完成后重试",
        ));
    }
    cancel::check(cancelled, STAGE)?;
    (hooks.resume)().map_err(|error| Failure::new(1, "runtime", error))?;
    cancel::check(cancelled, STAGE)?;
    let lease = (hooks.lease)(Duration::from_millis(100));
    cancel::check(cancelled, STAGE)?;
    if let Ok(lease) = lease {
        return Ok(Some(lease));
    }
    let worker = (hooks.worker)().map_err(|error| Failure::new(3, "xberg", error))?;
    tracing::info!("启动独立 OCR 的临时后台");
    let deadline = now() + Duration::from_secs(10);
    let mut child: Option<Child> = None;
    while now() < deadline {
        cancel::check(cancelled, STAGE)?;
        if (hooks.exiting)().map_err(|error| Failure::new(1, "runtime", error))? {
            return Err(Failure::new(
                1,
                "runtime",
                "秒启工具箱正在退出，请等待退出完成后重试",
            ));
        }
        let start = match child.as_mut() {
            None => true,
            Some(child) => match child.try_wait().map_err(|error| {
                tracing::error!(event = "ocr_background_wait_failed", peer_pid = child.id(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法查询 OCR 后台启动结果");
                Failure::new(1, "runtime", error.to_string()).at("background_start", "wait_failed")
            })? {
                None => false,
                Some(status) if status.success() => true, // 另一个候选仍持有后台实例。
                Some(status) => {
                    tracing::error!(event = "ocr_background_exited", peer_pid = child.id(), exit_code = status.code(), "OCR 后台就绪前退出");
                    return Err(Failure::new(
                        1,
                        "runtime",
                        format!("OCR 后台未能启动：{status}"),
                    ).at("background_start", "early_exit"));
                }
            },
        };
        cancel::check(cancelled, STAGE)?;
        if start {
            let launched = (hooks.spawn)(&worker).map_err(|error| {
                tracing::error!(event = "ocr_background_spawn_failed", error_type = ?error.kind(), error_code = error.raw_os_error(), "无法启动独立 OCR 的临时后台");
                Failure::new(1, "runtime", format!("无法启动 OCR 后台：{error}")).at("background_start", "spawn_failed")
            })?;
            tracing::info!(
                peer_pid = launched.id(),
                "独立 OCR 后台已启动，等待引擎就绪"
            );
            child = Some(launched);
        }
        // 只有准备阶段可重试；下文的识别请求只提交一次，不在响应丢失后重放。
        cancel::check(cancelled, STAGE)?;
        let lease = (hooks.lease)(Duration::from_millis(250));
        cancel::check(cancelled, STAGE)?;
        if let Ok(lease) = lease {
            return Ok(Some(lease));
        }
    }
    cancel::check(cancelled, STAGE)?;
    Err(Failure::new(1, "runtime", "OCR 后台启动超时，请稍后重试")
        .at("background_start", "readiness_timeout"))
}

#[cfg(windows)]
fn background_lease(cancelled: &AtomicBool) -> Result<Option<std::fs::File>, Failure> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut spawn = |path: &Path| {
        Command::new(path)
            .arg("--service--xberg")
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    ensure_background_with(
        BackgroundHooks {
            exiting: &mut jchtools_foundation::app_exit::exiting,
            resume: &mut xberg_runtime::resume_background,
            lease: &mut |timeout| xberg_runtime::startup_lease_cancellable(timeout, cancelled),
            worker: &mut jchtools_assets::snap_ocr_assets::worker_install_path,
            spawn: &mut spawn,
        },
        std::time::Instant::now,
        cancelled,
    )
}

#[cfg(not(windows))]
fn background_lease(_cancelled: &AtomicBool) -> Result<Option<std::fs::File>, Failure> {
    Ok(None)
}

type EngineRequest<'a> =
    dyn Fn(&Path, Value, Duration, &AtomicBool) -> Result<Value, CliRequestError> + 'a;

pub(super) struct RecognizeDeps<'a> {
    pub(super) runtime_lease: &'a dyn Fn() -> Result<Option<std::fs::File>, Failure>,
    pub(super) selected: &'a dyn Fn() -> Result<PathBuf, Failure>,
    pub(super) fetch: &'a dyn Fn(String) -> Result<Vec<u8>, Failure>,
    pub(super) local: &'a dyn Fn(Input) -> Result<Vec<u8>, Failure>,
    pub(super) ensure: &'a dyn Fn() -> Result<Option<std::fs::File>, Failure>,
    pub(super) request: &'a EngineRequest<'a>,
}

pub(super) fn map_engine_response(mut response: serde_json::Value) -> Result<String, Failure> {
    if response["ok"] != true {
        let (code, kind, reason) = match response["error_kind"].as_str() {
            Some("asset_invalid") => {
                return Err(Failure::new(
                    3,
                    "xberg",
                    format!(
                        "{}。请在秒启工具箱的「设置」中检查 Xberg 状态，并用安装包修复截图识别组件。",
                        response["error"].as_str().unwrap_or("Xberg 截图识别组件不可用")
                    ),
                ).at("engine_response", "asset_invalid"));
            }
            Some("input_invalid" | "invalid_request") => (2, "input", "input_rejected"),
            Some("timeout" | "timed_out") => (1, "inference", "timeout"),
            Some("process_exited") => (1, "inference", "process_exited"),
            Some("shared_runtime") => (1, "runtime", "shared_runtime"),
            _ => (1, "inference", "inference_rejected"),
        };
        return Err(Failure::new(
            code,
            kind,
            response["error"].as_str().unwrap_or("Xberg 截图推理失败"),
        )
        .at("engine_response", reason));
    }
    if response["error_kind"] == "no_text" {
        return Ok(String::new());
    }
    match response.get_mut("text").map(serde_json::Value::take) {
        Some(serde_json::Value::String(text)) => Ok(text),
        _ => Err(Failure::new(1, "runtime", "Xberg 截图响应缺少 text 字段")
            .at("engine_response", "missing_text")),
    }
}

pub(super) fn recognize_with(
    input: Input,
    deps: &RecognizeDeps<'_>,
    cancelled: &AtomicBool,
) -> Result<String, Failure> {
    let select = || -> Result<_, Failure> {
        cancel::check(cancelled, "engine_selection")?;
        let lease = (deps.runtime_lease)();
        cancel::check(cancelled, "engine_selection")?;
        let lease = lease?;
        let root = (deps.selected)();
        cancel::check(cancelled, "engine_selection")?;
        Ok((root?, lease))
    };
    cancel::check(cancelled, "input_read")?;
    let ((root, _runtime_lease), bytes) = match input {
        Input::Url(url) => {
            let runtime = select()?;
            let bytes = (deps.fetch)(url);
            cancel::check(cancelled, "input_download")?;
            (
                runtime,
                bytes.map_err(|error| {
                    if error.kind == "network" {
                        error.at("input_download", "image_download_failed")
                    } else {
                        error
                    }
                })?,
            )
        }
        input => {
            let bytes = (deps.local)(input);
            cancel::check(cancelled, "input_read")?;
            let bytes = bytes?;
            if bytes.is_empty() {
                return Err(Failure::input("图片内容为空，请检查文件或传入的图片数据")
                    .at("input_validation", "empty_image"));
            }
            (select()?, bytes)
        }
    };
    if bytes.is_empty() {
        return Err(Failure::input("下载内容为空，请确认 URL 直接返回图片")
            .at("input_validation", "empty_download"));
    }
    tracing::info!(
        component = "jchocr",
        event = "ocr_image_handoff_started",
        image_bytes = bytes.len(),
        command = "ocr_snapshot",
        "准备向共享引擎提交图片"
    );
    cancel::check(cancelled, "background_start")?;
    let lease = (deps.ensure)();
    cancel::check(cancelled, "background_start")?;
    let _lease = lease?;
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "jchocr",
        "ocr_inference",
        &operation_id,
    );
    let _entered = span.enter();
    let mut payload = json!({"command": "ocr_snapshot"});
    payload["diagnostic_id"] = Value::String(operation_id);
    payload["image_base64"] =
        Value::String(base64::engine::general_purpose::STANDARD.encode(bytes));
    cancel::check(cancelled, "engine_request")?;
    let response = (deps.request)(&root, payload, Duration::from_secs(600), cancelled);
    cancel::check(cancelled, "engine_request")?;
    map_engine_response(response.map_err(|error| match error {
        CliRequestError::TimedOut(message) => {
            Failure::new(1, "inference", message).at("engine_request", "timeout")
        }
        CliRequestError::Runtime(message) => {
            Failure::new(1, "runtime", message).at("engine_request", "request_failed")
        }
    })?)
}

pub(super) fn recognize(input: Input, cancelled: &AtomicBool) -> Result<String, Failure> {
    let deps = RecognizeDeps {
        runtime_lease: &|| {
            jchtools_foundation::xberg_settings::runtime_work_lease()
                .map(Some)
                .map_err(|error| {
                    Failure::new(1, "runtime", error)
                        .at("engine_selection", "runtime_work_lease_failed")
                })
        },
        selected: &|| selected_xberg(jchtools_foundation::xberg_settings::effective_directory()),
        fetch: &|url| fetch_image(url, cancelled),
        local: &|input| local_bytes(input, cancelled),
        ensure: &|| background_lease(cancelled),
        request: &xberg_runtime::request_cli,
    };
    recognize_with(input, &deps, cancelled)
}
