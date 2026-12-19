use base64::Engine as _;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::cli::{local_bytes, Failure, Input};
use super::download::fetch_image;

fn selected_xberg() -> Result<PathBuf, Failure> {
    let root = jchtools_foundation::xberg_settings::effective_directory()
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
    jchtools_xberg::xberg_runtime::validate_assets(&root, "snapshot").map_err(|error| {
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

#[cfg(windows)]
fn ensure_background() -> Result<Option<std::fs::File>, Failure> {
    use jchtools_xberg::xberg_runtime::startup_lease;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;
    if jchtools_foundation::app_exit::exiting()
        .map_err(|error| Failure::new(1, "runtime", error))?
    {
        return Err(Failure::new(
            1,
            "runtime",
            "秒启工具箱正在退出，请等待退出完成后重试",
        ));
    }
    jchtools_xberg::xberg_runtime::resume_background()
        .map_err(|error| Failure::new(1, "runtime", error))?;
    if cfg!(feature = "test-hooks")
        && std::env::var_os("JCHTOOLS_TEST_STATE_DIR").is_some()
        && std::env::var_os("JCHTOOLS_TEST_BUNDLED_WORKER").is_none()
    {
        return Ok(None);
    }
    if let Ok(lease) = startup_lease(Duration::from_millis(100)) {
        return Ok(Some(lease));
    }
    let worker = jchtools_assets::snap_ocr_assets::worker_install_path()
        .map_err(|error| Failure::new(3, "xberg", error))?;
    tracing::info!(worker = %worker.display(), "启动独立 OCR 的临时后台");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut child: Option<std::process::Child> = None;
    while Instant::now() < deadline {
        if jchtools_foundation::app_exit::exiting()
            .map_err(|error| Failure::new(1, "runtime", error))?
        {
            return Err(Failure::new(
                1,
                "runtime",
                "秒启工具箱正在退出，请等待退出完成后重试",
            ));
        }
        let start = match child.as_mut() {
            None => true,
            Some(child) => match child
                .try_wait()
                .map_err(|error| {
                    tracing::error!(event = "ocr_background_wait_failed", peer_pid = child.id(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法查询 OCR 后台启动结果");
                    Failure::new(1, "runtime", error.to_string()).at("background_start", "wait_failed")
                })?
            {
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
        if start {
            let launched = Command::new(&worker)
                .arg("--service--xberg")
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    tracing::error!(event = "ocr_background_spawn_failed", executable = %worker.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法启动独立 OCR 的临时后台");
                    Failure::new(1, "runtime", format!("无法启动 OCR 后台：{error}")).at("background_start", "spawn_failed")
                })?;
            tracing::info!(
                peer_pid = launched.id(),
                "独立 OCR 后台已启动，等待引擎就绪"
            );
            child = Some(launched);
        }
        // 只有准备阶段可重试；下文的识别请求只提交一次，不在响应丢失后重放。
        if let Ok(lease) = startup_lease(Duration::from_millis(250)) {
            return Ok(Some(lease));
        }
    }
    Err(Failure::new(1, "runtime", "OCR 后台启动超时，请稍后重试")
        .at("background_start", "readiness_timeout"))
}

pub(super) fn recognize(input: Input) -> Result<String, Failure> {
    let (root, bytes) = match input {
        Input::Url(url) => {
            let root = selected_xberg()?;
            (
                root,
                fetch_image(url)
                    .map_err(|error| error.at("input_download", "image_download_failed"))?,
            )
        }
        input => {
            let bytes = local_bytes(input)?;
            if bytes.is_empty() {
                return Err(Failure::input("图片内容为空，请检查文件或传入的图片数据")
                    .at("input_validation", "empty_image"));
            }
            (selected_xberg()?, bytes)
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
    #[cfg(windows)]
    let _lease = ensure_background()?;
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "jchocr",
        "ocr_inference",
        &operation_id,
    );
    let _entered = span.enter();
    let mut response = jchtools_xberg::xberg_runtime::request(&root,
        json!({"command":"ocr_snapshot","diagnostic_id":operation_id,"image_base64":base64::engine::general_purpose::STANDARD.encode(&bytes)}),
        Duration::from_secs(600), &AtomicBool::new(false))
        .map_err(|error| Failure::new(1, "runtime", error).at("engine_request", "request_failed"))?;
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
