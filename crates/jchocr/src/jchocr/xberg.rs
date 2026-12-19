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
        })?
        .ok_or_else(|| {
            Failure::new(
                3,
                "xberg",
                "未找到 OCR 引擎 Xberg。请在秒启工具箱的「设置」中检查状态，必要时用安装包修复。",
            )
        })?;
    if !root.is_absolute() {
        return Err(Failure::new(
            3,
            "xberg",
            "Xberg 目录无效。请在秒启工具箱的「设置」中检查引擎目录。",
        ));
    }
    jchtools_xberg::xberg_runtime::validate_assets(&root, "snapshot").map_err(|error| {
        Failure::new(
            3,
            "xberg",
            format!(
                "{error}。请在秒启工具箱的「设置」中检查 Xberg 状态，并用安装包修复截图识别组件。"
            ),
        )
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
                .map_err(|error| Failure::new(1, "runtime", error.to_string()))?
            {
                None => false,
                Some(status) if status.success() => true, // 另一个候选仍持有后台实例。
                Some(status) => {
                    return Err(Failure::new(
                        1,
                        "runtime",
                        format!("OCR 后台未能启动：{status}"),
                    ))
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
                    tracing::warn!(%error, "无法启动独立 OCR 的临时后台");
                    Failure::new(1, "runtime", format!("无法启动 OCR 后台：{error}"))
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
    Err(Failure::new(1, "runtime", "OCR 后台启动超时，请稍后重试"))
}

pub(super) fn recognize(input: Input) -> Result<String, Failure> {
    let (root, bytes) = match input {
        Input::Url(url) => {
            let root = selected_xberg()?;
            (root, fetch_image(url)?)
        }
        input => {
            let bytes = local_bytes(input)?;
            if bytes.is_empty() {
                return Err(Failure::input("图片内容为空，请检查文件或传入的图片数据"));
            }
            (selected_xberg()?, bytes)
        }
    };
    if bytes.is_empty() {
        return Err(Failure::input("下载内容为空，请确认 URL 直接返回图片"));
    }
    tracing::info!(component = "jchocr", event = "ocr_image_handoff_started", runtime_dir = %root.display(), image_bytes = bytes.len(), command = "ocr_snapshot", "向共享引擎提交图片");
    #[cfg(windows)]
    let _lease = ensure_background()?;
    let mut response = jchtools_xberg::xberg_runtime::request(&root,
        json!({"command":"ocr_snapshot","image_base64":base64::engine::general_purpose::STANDARD.encode(&bytes)}),
        Duration::from_secs(600), &AtomicBool::new(false))
        .map_err(|error| Failure::new(1, "runtime", error))?;
    if response["ok"] != true {
        let (code, kind) = match response["error_kind"].as_str() {
            Some("asset_invalid") => {
                return Err(Failure::new(
                    3,
                    "xberg",
                    format!(
                        "{}。请在秒启工具箱的「设置」中检查 Xberg 状态，并用安装包修复截图识别组件。",
                        response["error"].as_str().unwrap_or("Xberg 截图识别组件不可用")
                    ),
                ));
            }
            Some("input_invalid" | "invalid_request") => (2, "input"),
            _ => (1, "inference"),
        };
        return Err(Failure::new(
            code,
            kind,
            response["error"].as_str().unwrap_or("Xberg 截图推理失败"),
        ));
    }
    if response["error_kind"] == "no_text" {
        return Ok(String::new());
    }
    match response.get_mut("text").map(serde_json::Value::take) {
        Some(serde_json::Value::String(text)) => Ok(text),
        _ => Err(Failure::new(1, "runtime", "Xberg 截图响应缺少 text 字段")),
    }
}
