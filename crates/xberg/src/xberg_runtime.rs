//! XB-14～XB-17：所有调用通过当前用户会话的唯一代理访问一个 Xberg worker。
//! 代理独立于 GUI / 截图服务；客户端断开不关闭引擎 stdin，不终止其他请求。
use jchtools_foundation::logging;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 单条 IPC 消息的请求/响应共用上限；调用方须为 JSON envelope 预留空间。
/// 512 MiB 覆盖包含正文、图片、页和表数据的现有响应峰值，超限不得截断。
pub const MAX_MESSAGE_BYTES: u64 = 512 * 1024 * 1024;

static NEXT: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
#[path = "xberg_runtime_windows.rs"]
mod platform;

/// XB-22/XB-23：新 GUI 会话允许启动；托盘退出后当前会话不自动复活。
pub fn resume_background() -> Result<(), String> {
    #[cfg(windows)]
    {
        platform::resume_background()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}
pub fn background_allowed() -> Result<(), String> {
    #[cfg(windows)]
    {
        platform::background_allowed()
    }
    #[cfg(not(windows))]
    {
        Err("后台服务仅支持 Windows".into())
    }
}
/// 查询/退出代理不启动缺失的引擎；仅用于应用拥有的后台生命周期。
pub fn background_control(stop: bool) -> Result<Value, String> {
    #[cfg(windows)]
    {
        platform::background_control(stop)
    }
    #[cfg(not(windows))]
    {
        let _ = stop;
        Err("后台服务仅支持 Windows".into())
    }
}

/// 托盘专用：核验本安装的管道对端，并在停止时等待进程真正结束。
#[cfg(windows)]
pub fn tray_background_control(stop: bool) -> Result<Value, String> {
    platform::tray_background_control(stop)
}

#[cfg(windows)]
pub fn tray_force_background_exit() -> Result<Value, String> {
    platform::tray_force_background_exit()
}

/// 安装维护只查询或停止本安装的空闲代理，不启动或中断现有代理。
pub fn background_control_for_update(stop: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        platform::background_control_for_update(stop)
    }
    #[cfg(not(windows))]
    {
        let _ = stop;
        Err("后台服务仅支持 Windows".into())
    }
}

/// O-16/XB-23：仅用户显式强退且没有其他场景任务时终结本应用引擎。
pub fn force_background_exit() -> Result<Value, String> {
    #[cfg(windows)]
    {
        platform::force_background_exit()
    }
    #[cfg(not(windows))]
    {
        Err("后台服务仅支持 Windows".into())
    }
}

/// 在唯一代理的空闲边界激活随包目录；失败不提交来源，不中断在途推理。
pub fn activate_bundled_runtime(root: &Path, preserve_media: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        platform::activate_bundled_runtime(root, preserve_media)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, preserve_media);
        Err("共享 Xberg 目录迁移仅支持 Windows".into())
    }
}

pub fn serve() -> Result<(), String> {
    #[cfg(windows)]
    {
        platform::serve()
    }
    #[cfg(not(windows))]
    {
        Err("共享 Xberg 仅支持 Windows".into())
    }
}

/// 统一后台内运行共享引擎控制，停止引擎不会结束宿主进程。
#[cfg(windows)]
pub fn start_in_host() -> Result<(), String> {
    platform::start_in_host()
}

/// Windows 后台入口在初始化自身 IPC 前，释放启动方无关的捕获管道。
#[cfg(windows)]
pub fn release_launcher_pipes() {
    platform::close_inherited_pipes();
}

/// 独立 CLI 的临时宿主没有剩余连接时回收引擎；此入口不写托盘退出标记。
#[cfg(windows)]
pub fn retire_idle_host() -> Result<bool, String> {
    if !platform::retire_idle_host() {
        return Ok(false);
    }
    platform::wait_for_hosted_stop(Duration::from_secs(5))?;
    Ok(true)
}

/// 临时客户端在提交前建立租约，避免刚握手的后台被误判空闲。
#[cfg(windows)]
pub fn startup_lease(timeout: Duration) -> Result<std::fs::File, String> {
    platform::startup_lease(timeout)
}

/// 每次请求独立连接代理，响应使用全局唯一 ID；图像与正文仅存在于内存。
pub fn request(
    root: &Path,
    mut request: Value,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    let operation_id = diagnostic_id(request["diagnostic_id"].as_str())
        .map_or_else(logging::new_operation_id, str::to_owned);
    // 仅在 JchTools 内部消费诊断元数据；外部 Xberg worker 协议保持不变。
    if let Some(fields) = request.as_object_mut() {
        fields.remove("diagnostic_id");
    }
    let span = logging::operation_span_with_id("xberg_runtime", "request", &operation_id);
    let _entered = span.enter();
    let started = std::time::Instant::now();
    let command = diagnostic_command(request["command"].as_str());
    if command == "keepalive" {
        tracing::debug!(
            event = "xberg_request_started",
            command,
            root = %root.display(),
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "共享引擎请求开始"
        );
    } else {
        tracing::info!(
            event = "xberg_request_started",
            command,
            root = %root.display(),
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "共享引擎请求开始"
        );
    }
    let mut stage = "preflight";
    let mut request_id = None;
    let result: Result<Value, String> = (|| {
        if cancel.load(Ordering::Acquire) {
            stage = "preflight_cancelled";
            return Err("请求已取消".into());
        }
        if timeout.is_zero() {
            stage = "preflight_timeout";
            return Err("Xberg 请求已超时".into());
        }
        let budget_started = std::time::Instant::now();
        if matches!(
            request["command"].as_str(),
            Some("extract" | "ocr_snapshot" | "transcribe")
        ) {
            stage = "capabilities_handshake";
            let capabilities = self::request(
                root,
                json!({"command":"capabilities","diagnostic_id":operation_id}),
                timeout.min(Duration::from_secs(15)),
                cancel,
            )
            .and_then(checked)
            .map_err(|error| {
                format!("Xberg 共享接口不可用：能力握手失败（不会启动备用引擎）：{error}")
            })?;
            stage = "capabilities_validate";
            validate_capabilities(
                &capabilities,
                request["command"].as_str().unwrap_or_default(),
            )?;
        }
        stage = "request_budget";
        let timeout = timeout.saturating_sub(budget_started.elapsed());
        if timeout.is_zero() {
            return Err("Xberg 请求已超时（能力查询占用预算）".into());
        }
        stage = "request_id";
        let id = format!(
            "{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        request_id = Some(id.clone());
        tracing::debug!(event = "xberg_request_dispatch", request_id = %id, attempt = 1, command, root = %root.display(), "共享引擎请求发送");
        request["id"] = json!(id);
        request["timeout_ms"] = json!(u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1));
        stage = "broker_request";
        #[cfg(windows)]
        {
            platform::request(root, &request, timeout, cancel, &operation_id)
        }
        #[cfg(not(windows))]
        {
            let _ = (root, request);
            Err("共享 Xberg 仅支持 Windows".into())
        }
    })();
    let elapsed_ms = logging::elapsed_ms(started);
    match &result {
        Ok(response) if response["ok"] == true => {
            if command == "keepalive" {
                tracing::debug!(
                    event = "xberg_request_completed",
                    request_id = request_id.as_deref(),
                    attempt = 1,
                    command,
                    elapsed_ms,
                    result = "ok",
                    "共享引擎请求完成"
                );
            } else {
                tracing::info!(
                    event = "xberg_request_completed",
                    request_id = request_id.as_deref(),
                    attempt = 1,
                    command,
                    elapsed_ms,
                    result = "ok",
                    "共享引擎请求完成"
                );
            }
        }
        Ok(response) => tracing::warn!(
            event = "xberg_request_failed",
            request_id = request_id.as_deref(),
            attempt = 1,
            command,
            elapsed_ms,
            stage = "remote",
            error_kind = diagnostic_error_kind(response),
            "共享引擎返回失败终态"
        ),
        Err(_) => tracing::warn!(
            event = "xberg_request_failed",
            request_id = request_id.as_deref(),
            attempt = 1,
            command,
            elapsed_ms,
            stage,
            "共享引擎请求失败"
        ),
    }
    result
}

pub(super) fn diagnostic_id(value: Option<&str>) -> Option<&str> {
    value.filter(|value| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

// 只允许协议已知的枚举；引擎字段不能作为任意正文进入诊断日志。
pub(super) fn diagnostic_command(command: Option<&str>) -> &'static str {
    match command {
        Some("extract") => "extract",
        Some("transcribe") => "transcribe",
        Some("ocr_snapshot") => "ocr_snapshot",
        Some("capabilities") => "capabilities",
        Some("formats") => "formats",
        Some("keepalive") => "keepalive",
        Some("snapshot_state") => "snapshot_state",
        Some("cancel") => "cancel",
        Some("broker-state") => "broker_state",
        Some("broker-stop") => "broker_stop",
        Some("broker-update-state") => "broker_update_state",
        Some("broker-update-stop") => "broker_update_stop",
        Some("broker-force-stop") => "broker_force_stop",
        Some("broker-activate-bundled") => "broker_activate_bundled",
        _ => "unknown",
    }
}

pub(super) fn diagnostic_error_kind(response: &Value) -> &'static str {
    match response["error_kind"].as_str() {
        Some("cancelled" | "canceled") => "cancelled",
        Some("timeout" | "timed_out") => "timeout",
        Some("process_exited") => "process_exited",
        Some("response_too_large") => "response_too_large",
        Some("shared_runtime") => "shared_runtime",
        Some("unsupported") => "unsupported",
        Some("invalid_request") => "invalid_request",
        _ => "remote_error",
    }
}

fn validate_capabilities(capabilities: &Value, command: &str) -> Result<(), String> {
    let supports = |name: &str| {
        capabilities["commands"]
            .as_array()
            .is_some_and(|commands| commands.iter().any(|command| command == name))
    };
    let version = capabilities["protocol_version"].as_u64();
    let rejection = if version.unwrap_or(0) < 2 {
        Some("protocol_version")
    } else if capabilities["cancellation"] != "cooperative" {
        Some("cooperative_cancellation")
    } else if capabilities["timeout_ms"] != true {
        Some("request_timeout")
    } else if capabilities["document_snapshot_concurrent"] != true {
        Some("cross_scenario_concurrency")
    } else if !supports("cancel") {
        Some("cancel_command")
    } else if !supports(command) {
        Some("requested_command")
    } else {
        None
    };
    let log_rejected = |reason: &'static str| {
        tracing::error!(
            event = "xberg_capability_rejected",
            stage = "capabilities_validate",
            reason,
            protocol_version = version,
            command = diagnostic_command(Some(command)),
            inference_submitted = false,
            "引擎缺少所需能力，未提交推理请求"
        );
    };
    if let Some(reason) = rejection {
        log_rejected(reason);
        return Err("Xberg 共享接口阻塞：需要协议 v2、跨场景并发、请求级取消和超时；当前引擎不满足，未提交推理".into());
    }
    // 命令表也包含未编译场景的错误应答入口；显式否定不能被命令名掩盖。
    // 旧 v2 可省略后端枚举；媒体另须明确具备 T-19 的流式路径能力。
    if command == "extract" && capabilities["paddle_ocr"] == false {
        log_rejected("paddle_ocr");
        return Err(
            "Xberg 文档能力不匹配：需要已编译的 paddle-ocr 后端；当前引擎不满足，未提交推理".into(),
        );
    }
    if command == "transcribe" && capabilities["transcription"] == false {
        log_rejected("transcription");
        return Err(
            "Xberg 媒体能力不匹配：需要已编译的 SenseVoice 转录链路；当前引擎不满足，未提交推理"
                .into(),
        );
    }
    if command == "transcribe" && capabilities["transcription_streaming_path"] != true {
        log_rejected("transcription_streaming_path");
        return Err("Xberg 媒体能力不匹配：需要支持流式路径转录的新运行时；当前引擎可能整文件读取，未提交推理".into());
    }
    Ok(())
}

pub fn checked(response: Value) -> Result<Value, String> {
    if response["ok"] == true {
        return Ok(response);
    }
    Err(format!(
        "Xberg {}：{}",
        response["error_kind"].as_str().unwrap_or("请求失败"),
        response["error"].as_str().unwrap_or("无详细信息")
    ))
}

/// 启动基线声明文档场景差异和已编译的转录能力。音频 DLL/模型只在转录请求时
/// 惰性加载；缺失不阻止基础 worker 启动，同目录补齐后无需重启或卸载其他模型。
pub fn startup_config(_root: &Path) -> Result<Value, String> {
    let mut config: Value =
        serde_json::from_str(include_str!("../../../resources/markdown-xberg.json"))
            .map_err(|e| e.to_string())?;
    // T-19：仅在握手确认真实流式路径后提交媒体；墙钟预算仍由请求携带。
    config["transcription"] = json!({
        "enabled": true,
        "max_bytes": null,
        "max_duration_ms": null
    });
    Ok(config)
}

/// XB-19：每个场景只要求自己的模型与运行库。公共 EXE/运行库仍按固定清单校验。
#[must_use]
pub fn asset_for_scenario(path: &str, scenario: &str) -> bool {
    if path.starts_with("samples/") || path == "xberg.cmd" {
        return false;
    }
    if path == "models/paddleocr-onnx-models-LICENSE.txt" {
        return matches!(scenario, "document" | "snapshot");
    }
    if path.starts_with("models/snapshot-ocr/") {
        return scenario == "snapshot";
    }
    if path.starts_with("models/sense_voice_")
        || path.starts_with("models/vad/")
        || path.starts_with("ffmpeg/")
    {
        return scenario == "media";
    }
    if path.starts_with("models/") {
        return scenario == "document";
    }
    true
}

/// 运行时对共享 Xberg 目录的场景成员检查（XB-19；XB-09 2026-10-02 修订后
/// 口径）：只检查该场景所需成员是否在场，不比对大小与 SHA-256——用户可
/// 自行替换或更新引擎版本；成员缺失时明确报错指认，不冒称就绪。截图服务
/// 独立启动时仍走同一检查，不能因绕过 GUI 而只检查同名文件。
pub fn validate_assets(root: &Path, scenario: &str) -> Result<(), String> {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../resources/markdown-assets.json"))
            .map_err(|e| e.to_string())?;
    for member in manifest["xberg"]["members"]
        .as_array()
        .ok_or("Xberg 固定清单缺少成员")?
    {
        let path = member["path"].as_str().ok_or("Xberg 固定清单路径无效")?;
        if !asset_for_scenario(path, scenario) {
            continue;
        }
        if !root.join(path).is_file() {
            return Err(format!("Xberg 资产 {path} 缺失（目录 {}）", root.display()));
        }
    }
    Ok(())
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(any(test, feature = "test-hooks"))]
#[cfg(test)]
mod tests {
    use super::*;

    /// 覆盖 O-09/T-06/XB-19：共同 PaddleOCR 许可也是截图必需成员，
    /// 缺失时不可报告就绪；该许可不扩大为媒体场景依赖。
    #[test]
    fn snapshot_requires_shared_paddleocr_license() {
        let root = tempfile::tempdir().expect("创建隔离运行目录");
        let license = "models/paddleocr-onnx-models-LICENSE.txt";
        let manifest: Value =
            serde_json::from_str(include_str!("../../../resources/markdown-assets.json"))
                .expect("读取共享资产清单");
        for member in manifest["xberg"]["members"].as_array().expect("资产成员") {
            let path = member["path"].as_str().expect("成员路径");
            if path == license || !asset_for_scenario(path, "snapshot") {
                continue;
            }
            let target = root.path().join(path);
            std::fs::create_dir_all(target.parent().expect("成员父目录")).expect("创建成员目录");
            std::fs::write(target, b"synthetic asset").expect("写入存在性夹具");
        }
        let error = validate_assets(root.path(), "snapshot")
            .expect_err("缺少共享 PaddleOCR 许可不得报告截图资产就绪");
        assert!(error.contains(license), "必须明确指出缺失许可：{error}");
        assert!(asset_for_scenario(license, "document"));
        assert!(!asset_for_scenario(license, "media"));
        std::fs::write(root.path().join(license), b"synthetic license")
            .expect("补齐许可存在性夹具");
        validate_assets(root.path(), "snapshot").expect("补齐共同许可后截图资产就绪");
    }

    /// 覆盖 XB-06/XB-09：命令名称存在不代表对应场景的推理后端已编译。
    /// Xberg 在 feature 关闭时仍列出 extract/transcribe，必须读取能力布尔值。
    #[test]
    fn scene_capabilities_require_compiled_backends() {
        let mut capabilities = json!({
            "ok": true,
            "commands": ["extract", "ocr_snapshot", "transcribe", "cancel"],
            "protocol_version": 2,
            "cancellation": "cooperative",
            "timeout_ms": true,
            "document_snapshot_concurrent": true,
            "paddle_ocr": false,
            "transcription": false
        });
        let document_error = validate_capabilities(&capabilities, "extract")
            .expect_err("文档不得退回无 PaddleOCR 的后端");
        assert!(document_error.contains("paddle-ocr"));
        let media_error = validate_capabilities(&capabilities, "transcribe")
            .expect_err("媒体不得提交到未编译的转录命令");
        assert!(media_error.contains("SenseVoice"));
        validate_capabilities(&capabilities, "ocr_snapshot")
            .expect("截图不依赖文档和媒体的编译能力");

        capabilities["paddle_ocr"] = json!(true);
        validate_capabilities(&capabilities, "extract").expect("文档后端已编译");
        assert!(validate_capabilities(&capabilities, "transcribe").is_err());
        capabilities["transcription"] = json!(true);
        assert!(validate_capabilities(&capabilities, "transcribe").is_err(),
            "T-19：未声明流式路径能力时不得提交可能整文件读取的媒体请求");
        capabilities["transcription_streaming_path"] = json!(true);
        validate_capabilities(&capabilities, "transcribe").expect("媒体后端与真实流式路径能力已就绪");

        capabilities.as_object_mut().unwrap().remove("paddle_ocr");
        capabilities.as_object_mut().unwrap().remove("transcription");
        validate_capabilities(&capabilities, "extract").expect("旧 v2 缺字段沿用既有语义");
        validate_capabilities(&capabilities, "transcribe").expect("旧 v2 缺字段沿用既有语义");
        validate_capabilities(&capabilities, "ocr_snapshot")
            .expect("缺少其他场景能力字段不阻止独立截图");
        capabilities.as_object_mut().unwrap().remove("transcription_streaming_path");
        assert!(validate_capabilities(&capabilities, "transcribe").is_err(),
            "T-19：旧协议不能借可选后端字段绕过流式能力要求");
        capabilities["transcription_streaming_path"] = json!(false);
        assert!(validate_capabilities(&capabilities, "transcribe").is_err());
        validate_capabilities(&capabilities, "extract").expect("媒体升级要求不阻止文档");
        validate_capabilities(&capabilities, "ocr_snapshot").expect("媒体升级要求不阻止截图");
    }

    #[test]
    fn legacy_capabilities_without_handshake_fields_are_rejected() {
        let legacy = json!({
            "ok": true,
            "commands": ["extract", "ocr_snapshot", "cancel"]
        });
        let error = validate_capabilities(&legacy, "extract")
            .expect_err("缺少能力握手字段不得按旧成员清单放行");
        assert!(error.contains("协议 v2"));
    }

    #[test]
    fn unsupported_capabilities_response_is_explicitly_rejected() {
        let error = checked(json!({
            "ok": false,
            "error": "unsupported command 'capabilities'"
        }))
        .expect_err("旧 worker 不支持 capabilities 时必须明确失败");
        assert!(error.contains("unsupported command 'capabilities'"));
    }
}
