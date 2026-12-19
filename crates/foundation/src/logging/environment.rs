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

pub(super) fn visible_value(name: &str, value: &OsStr) -> String {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::ffi::OsString;
    use std::io;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone)]
    struct VecWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for VecWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl MakeWriter<'_> for VecWriter {
        type Writer = Self;
        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn proxy_authority_keeps_only_scheme_and_host() {
        assert_eq!(
            proxy_authority("http://user:secret@h:8080/p?q=1"),
            "http://h:8080"
        );
        assert_eq!(proxy_authority("SOCKS5://h:1080"), "SOCKS5://h:1080");
        assert_eq!(proxy_authority("h:8080"), "h:8080");
        assert_eq!(proxy_authority("ftp://h:21"), "[unsupported_scheme]");
        assert_eq!(proxy_authority("http://"), "[invalid_endpoint]");
        assert_eq!(proxy_authority("http://h%3a1"), "[invalid_endpoint]");
        assert_eq!(proxy_authority(r"http://h\1"), "[invalid_endpoint]");
        assert_eq!(proxy_authority("http://h 1"), "[invalid_endpoint]");
        assert_eq!(
            proxy_authority("https://[::1]:8443/x"),
            "https://[::1]:8443"
        );
    }

    #[test]
    fn visible_value_classifies_names_without_leaking_credentials() {
        assert_eq!(visible_value("JCHTOOLS_ANY", OsStr::new("")), "");
        assert_eq!(
            visible_value("HTTP_PROXY", OsStr::new("http://bob:secret@h:3128/p")),
            "http://h:3128"
        );
        assert_eq!(visible_value("USERNAME", OsStr::new("Alice")), "Alice");
        assert_eq!(
            visible_value("SOME_SECRET", OsStr::new("x")),
            "[unclassified]"
        );
        assert_eq!(visible_value("PATH", OsStr::new("C:\\tools")), "C:\\tools");
    }

    #[cfg(windows)]
    #[test]
    fn visible_value_marks_non_unicode_values() {
        use std::os::windows::ffi::OsStringExt;
        let value = OsString::from_wide(&[0xD800]);
        assert_eq!(visible_value("PATH", &value), "[non_unicode]");
    }

    #[test]
    fn environment_var_returns_the_value_it_logs() {
        let key = "JCHTOOLS_FOUNDATION_ENV_TEST";
        let _lock = crate::test_support::env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(key);
        assert_eq!(environment_var(key), None);
        std::env::set_var(key, "present-value");
        assert_eq!(environment_var(key), Some(OsString::from("present-value")));
        std::env::set_var(key, "");
        assert_eq!(environment_var(key), Some(OsString::new()));
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn child_environment_logs_redacted_overrides() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = VecWriter(captured.clone());
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(writer),
            ),
        );
        let mut command = std::process::Command::new("tool");
        command
            .env("USERNAME", "Alice")
            .env(
                "HTTP_PROXY",
                "http://bob:private-key@server.internal:3128/path",
            )
            .env("PRIVATE_CREDENTIAL", "hidden-credential")
            .env_remove("HF_HOME");
        tracing::dispatcher::with_default(&dispatch, || {
            child_environment(&command, "test-request");
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(text.contains("child_environment_configured"), "{text}");
        assert!(text.contains("test-request"), "{text}");
        assert!(text.contains("Alice"), "{text}");
        assert!(text.contains("server.internal:3128"), "{text}");
        assert!(
            text.contains("\"remove\"") || text.contains("remove"),
            "{text}"
        );
        assert!(!text.contains("private-key"), "{text}");
        assert!(
            !text.contains("hidden-credential"),
            "未分类变量不得输出原值：{text}"
        );
    }
}
