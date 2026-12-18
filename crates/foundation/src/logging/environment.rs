//! 只观察业务实际读取或为子进程明确设置的变量，不枚举继承环境。
use super::{elapsed_ms, new_operation_id, safe_error};
use std::ffi::{OsStr, OsString};
use std::time::Instant;

/// 代理配置可能带 userinfo、查询参数或 PAC 地址，只保留端点。
pub(crate) fn proxy_authority(raw: &str) -> String {
    let (scheme, rest) = raw.trim().split_once("://").unwrap_or(("", raw.trim()));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    if host.is_empty() || host.contains(['\\', '%']) || host.chars().any(char::is_whitespace) {
        return "[invalid_endpoint]".into();
    }
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "socks" | "socks4" | "socks5" | "socks5h" => {
            format!("{scheme}://{host}")
        }
        "" => host.to_owned(),
        _ => "[unsupported_scheme]".into(),
    }
}

fn visible_value(name: &str, value: &OsStr) -> String {
    let Some(text) = value.to_str() else {
        return "[non_unicode]".into();
    };
    if text.is_empty() {
        return String::new();
    }
    match name.to_ascii_uppercase().as_str() {
        "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" => proxy_authority(text),
        "PATH"
        | "USERPROFILE"
        | "LOCALAPPDATA"
        | "USERNAME"
        | "JCH_LOG_LEVEL"
        | "NODEFAULTCURRENTDIRECTORYINEXEPATH"
        | "HF_HUB_OFFLINE"
        | "HUGGINGFACE_HUB_OFFLINE"
        | "TRANSFORMERS_OFFLINE"
        | "HF_DATASETS_OFFLINE"
        | "NO_COLOR"
        | "ORT_DYLIB_PATH"
        | "HF_HOME"
        | "HF_HUB_CACHE"
        | "XBERG_MAX_REQUEST_BODY_BYTES"
        | "XBERG_API_ALLOW_LOCAL_URI_INPUTS"
        | "XBERG_ORT_EP"
        | "XBERG_SENSEVOICE_MODEL_DIR"
        | "XBERG_SHERPA_DLL_DIR"
        | "XBERG_FFMPEG_DLL_DIR"
        | "XBERG_CACHE_DIR"
        | "XBERG_PERF_LOG_DIR" => safe_error(text),
        _ => "[unclassified]".into(),
    }
}

/// 与 std::env::var_os 返回语义相同，记录本次读取的快照。
#[must_use]
pub fn environment_var(name: &str) -> Option<OsString> {
    let started = Instant::now();
    let request_id = new_operation_id();
    let _scope = tracing::info_span!("environment", operation_id = %request_id, %request_id, attempt = 1, variable = name, scope = "process").entered();
    tracing::debug!(event = "environment_read_started", "读取进程环境变量");
    let result = std::env::var_os(name);
    let state = match &result {
        None => "missing",
        Some(value) if value.is_empty() => "empty",
        Some(value) if value.to_str().is_none() => "non_unicode",
        Some(_) => "present",
    };
    tracing::debug!(
        event = "environment_read_completed",
        state,
        value = result.as_ref().map(|v| visible_value(name, v)),
        elapsed_ms = elapsed_ms(started),
        "已读取进程环境变量"
    );
    result
}

/// 配置完成后、启动前记录实际覆盖列表。进程是否启动由对应的 spawn 事件确认。
pub fn child_environment(command: &std::process::Command, request_id: &str) {
    for (key, value) in command.get_envs() {
        let name = key.to_string_lossy();
        tracing::debug!(event = "child_environment_configured", request_id, attempt = 1,
            executable = %command.get_program().to_string_lossy(), scope = "child",
            variable = %name, action = if value.is_some() { "set" } else { "remove" },
            value = value.map(|v| visible_value(&name, v)), result = "configured",
            "子进程环境覆盖已配置");
    }
}
