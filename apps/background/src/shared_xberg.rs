//! 截图服务仅是共享引擎的客户端，退出/取消不得结束其他场景。
//!
//! 错误与模型状态类型（O-30 分类、SNAP-17 状态）定义于此，供服务与共享
//! 引擎客户端复用。
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 客户端错误（O-30 分类：取消 / 推理失败 / 子进程退出 / 通信失败 / 超时）。
#[derive(Debug, Clone)]
pub(crate) enum ClientError {
    /// 用户取消：请求级协作取消；调用方可重建本场景客户端，但不得终止共享引擎（XB-08/XB-17）。
    Cancelled,
    /// Xberg 返回的失败响应（`ok:false`；消息不含图像内容）。`kind` 是响应的
    /// 结构化 `error_kind`，与 Xberg `snapshot_ocr.rs` 的取值全集对齐：
    /// `asset_invalid` / `input_invalid` / `no_text` / `cancelled` / `internal`
    /// （SNAP-15）；旧版 Xberg 或非快照失败响应可能缺失（`None`）。注意
    /// `ok:true` + `error_kind:"no_text"` 是无文字图片的成功响应，不走本变体。
    Backend {
        /// 一行用户可读的错误摘要（不含图像内容）。
        message: String,
        /// 结构化错误类别（缺失为 `None`）。
        kind: Option<String>,
    },
    /// 请求级超时：引擎在超时上限内未完成响应。
    Timeout,
    /// 推理进程已退出（携带已知时的退出码）。
    ProcessExited(Option<i32>),
    /// 与引擎的通信失败。
    Io(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "用户取消识别"),
            Self::Backend { message, .. } => write!(formatter, "{message}"),
            Self::Timeout => write!(formatter, "识别超时：推理子进程未在超时上限内响应"),
            Self::ProcessExited(code) => match code {
                Some(code) => write!(formatter, "推理子进程已退出（退出码 {code}）"),
                None => write!(formatter, "推理子进程已退出"),
            },
            Self::Io(message) => write!(formatter, "与推理子进程的通信失败：{message}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    pub(crate) fn diagnostic_kind(&self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::ProcessExited(_) => "process_exited",
            Self::Io(_) => "communication",
            Self::Backend { kind, .. } => match kind.as_deref() {
                Some("asset_invalid") => "asset_invalid",
                Some("input_invalid") => "input_invalid",
                Some("internal") => "internal",
                Some("shared_runtime") => "shared_runtime",
                _ => "backend",
            },
        }
    }
}

/// `snapshot_state` 报告的截图通道状态（Xberg 侧 SNAP-17）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotState {
    /// 尚未发起过识别请求（模型懒加载前）。
    Uninitialized,
    /// 模型正在加载（仅在请求处理中可观察）。
    Loading,
    /// 模型已就绪且常驻。
    Ready,
    /// 上次加载失败；携带一行错误摘要。
    Error(String),
}

impl SnapshotState {
    /// O-13 的模型状态字符串（与主程序/管道协议的取值一致）。
    #[must_use]
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Uninitialized => "uninitialized",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Error(_) => "error",
        }
    }
}

fn classify_backend_response(result: &Value) -> Option<ClientError> {
    if result["ok"] == true {
        return None;
    }
    let message = result["error"]
        .as_str()
        .unwrap_or("共享 Xberg 请求失败")
        .to_owned();
    let kind = result["error_kind"].as_str().map(str::to_owned);
    if kind.as_deref() == Some("cancelled") {
        return Some(ClientError::Cancelled);
    }
    if matches!(kind.as_deref(), Some("timeout" | "timed_out")) {
        return Some(ClientError::Timeout);
    }
    if kind.as_deref() == Some("process_exited") {
        return Some(ClientError::ProcessExited(None));
    }
    Some(ClientError::Backend { message, kind })
}

fn classify_runtime_error(message: String) -> ClientError {
    let lower = message.to_ascii_lowercase();
    // S8-03：请求入口即取消的文案（「请求已取消」，不含超时字样）归入取消，
    // 不得落入 Io 按通信失败处置（那会把用户取消降级成错误并触发模型降级）。
    if message.contains("请求已取消") {
        ClientError::Cancelled
    } else if message.contains("超时")
        || message.contains("期限已到")
        || lower.contains("timeout")
        || lower.contains("timed out")
    {
        ClientError::Timeout
    } else if message.contains("进程已退出") || lower.contains("process exited") {
        ClientError::ProcessExited(None)
    } else {
        ClientError::Io(message)
    }
}

type RequestTransport = fn(&Path, Value, Duration, &AtomicBool) -> Result<Value, String>;

/// 在决定本次请求的共享目录前完成耗时的图像编码。
pub(crate) struct SnapshotImage(String);

impl SnapshotImage {
    pub(crate) fn encode(png: &[u8]) -> Self {
        jchtools_foundation::perf_span!("screenshot_ocr_request_encode");
        Self(base64::engine::general_purpose::STANDARD.encode(png))
    }

    #[cfg(test)]
    pub(crate) fn decode(self) -> Result<Vec<u8>, base64::DecodeError> {
        base64::engine::general_purpose::STANDARD.decode(self.0)
    }
}

pub(crate) struct SharedXbergClient<S = RequestTransport> {
    root: PathBuf,
    send: S,
}

impl SharedXbergClient {
    pub(crate) fn directory(&self) -> &Path {
        &self.root
    }

    pub(crate) fn connect(root: &Path) -> Self {
        Self::with_transport(root, crate::xberg_runtime::request)
    }
}

impl<S: FnMut(&Path, Value, Duration, &AtomicBool) -> Result<Value, String>> SharedXbergClient<S> {
    fn with_transport(root: &Path, send: S) -> Self {
        Self {
            root: root.to_path_buf(),
            send,
        }
    }

    fn request(
        &mut self,
        command: &'static str,
        mut value: Value,
        cancel: &AtomicBool,
    ) -> Result<Value, ClientError> {
        #[cfg(feature = "perf-tracing")]
        let task_parent = tracing::Span::current();
        let diagnostic_id = crate::logging::new_operation_id();
        let span =
            crate::logging::operation_span_with_id("snap_ocr_client", command, &diagnostic_id);
        let _entered = span.enter();
        // 共享请求包含引擎/IPC等待：只持有 span，避免把等待当作本线程计算。
        #[cfg(feature = "perf-tracing")]
        let perf_request = tracing::info_span!(
            target: "perf", parent: &task_parent, "screenshot_shared_request", command
        );
        value["command"] = json!(command);
        value["diagnostic_id"] = Value::String(diagnostic_id);
        let started = std::time::Instant::now();
        tracing::debug!(
            event = "ocr_request_started",
            command,
            timeout_ms = 600_000,
            "请求共享截图推理"
        );
        // 共享运行时负责持有原截图请求直到真实终态；取消 ACK 不会让调用返回。
        // 传输/超时/引擎退出保留各自分类，不用取消标志掩盖未证实的结果。
        let outcome = (|| {
            let result = (self.send)(&self.root, value, Duration::from_secs(600), cancel)
                .map_err(classify_runtime_error)?;
            if let Some(error) = classify_backend_response(&result) {
                return Err(error);
            }
            // 此处已收到原请求终态；即使引擎未采纳取消而返回成功，也不显示
            // 用户已取消的截图结果。不能将此规则用于传输错误或请求等待阶段。
            if cancel.load(Ordering::Acquire) {
                return Err(ClientError::Cancelled);
            }
            Ok(result)
        })();
        match &outcome {
            Ok(response) => tracing::debug!(
                event = "ocr_request_completed",
                elapsed_ms = crate::logging::elapsed_ms(started),
                peer_pid = response["jchtools_xberg_pid"].as_u64(),
                "共享截图推理请求完成"
            ),
            Err(ClientError::Cancelled) => tracing::info!(
                component = "snap_ocr_client",
                event = "ocr_request_cancelled",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "共享截图推理请求已取消"
            ),
            Err(error) => tracing::error!(
                event = "ocr_request_failed",
                stage = "request",
                error_type = error.diagnostic_kind(),
                exit_code = match error {
                    ClientError::ProcessExited(code) => *code,
                    _ => None,
                },
                elapsed_ms = crate::logging::elapsed_ms(started),
                "共享截图推理请求失败"
            ),
        }
        #[cfg(feature = "perf-tracing")]
        tracing::info!(
            target: "perf",
            parent: &perf_request,
            event = "screenshot_shared_request_done",
            result = match &outcome {
                Ok(_) => "success",
                Err(error) => error.diagnostic_kind(),
            },
            command,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "共享截图请求到达原请求终态"
        );
        outcome
    }
    pub(crate) fn recognize(
        &mut self,
        image: SnapshotImage,
        cancel: &AtomicBool,
    ) -> Result<Option<String>, ClientError> {
        let mut payload = json!({});
        payload["image_base64"] = Value::String(image.0);
        let response = self.request("ocr_snapshot", payload, cancel)?;
        parse_recognize_response(&response)
    }
    pub(crate) fn snapshot_state(&mut self) -> Result<SnapshotState, ClientError> {
        let response = self.request("snapshot_state", json!({}), &AtomicBool::new(false))?;
        let state = parse_snapshot_state(&response);
        tracing::debug!(
            event = "ocr_snapshot_state",
            result = state.as_str(),
            "共享截图模型状态已返回"
        );
        Ok(state)
    }
}

/// 识别响应解析：无文字或空白文本归一化为 None，缺 text 字段为通信错误。
fn parse_recognize_response(response: &Value) -> Result<Option<String>, ClientError> {
    if response["error_kind"] == "no_text" {
        tracing::debug!(
            event = "ocr_text_result",
            result = "empty",
            text_bytes = 0,
            "截图推理返回无文字"
        );
        return Ok(None);
    }
    let text = response["text"].as_str().ok_or_else(|| {
        tracing::error!(
            event = "ocr_response_invalid",
            stage = "decode_text",
            error_type = "missing_text",
            "截图响应缺少文本字段"
        );
        ClientError::Io("截图响应缺少 text 字段".into())
    })?;
    tracing::debug!(
        event = "ocr_text_result",
        result = if text.trim().is_empty() {
            "empty"
        } else {
            "success"
        },
        text_bytes = text.len(),
        "截图推理文本已在内存解析"
    );
    Ok((!text.trim().is_empty()).then(|| text.to_owned()))
}

/// 模型状态响应解析：未知状态归一化为带摘要的 Error。
fn parse_snapshot_state(response: &Value) -> SnapshotState {
    match response["state"].as_str() {
        Some("ready") => SnapshotState::Ready,
        Some("loading") => SnapshotState::Loading,
        Some("uninitialized") => SnapshotState::Uninitialized,
        _ => SnapshotState::Error(
            response["error"]
                .as_str()
                .unwrap_or("未知截图模型状态")
                .into(),
        ),
    }
}

#[cfg(test)]
#[path = "service/protocol/test_events.rs"]
mod test_events;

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
#[cfg(test)]
mod tests {
    use super::{
        classify_backend_response, classify_runtime_error, parse_recognize_response,
        parse_snapshot_state, AtomicBool, ClientError, Duration, Ordering, Path, SharedXbergClient,
        SnapshotImage, SnapshotState,
    };
    use super::test_events::capture;
    use serde_json::{json, Value};
    use tracing::Level;

    #[test]
    fn diagnostics_separate_empty_text_cancel_and_error_without_recording_recognized_text() {
        for (wire, observed, severity) in [
            (json!({"ok": true, "text": "private-ocr-text", "jchtools_xberg_pid": 42}), "ocr_request_completed", Level::DEBUG),
            (json!({"ok": true, "text": " \n"}), "ocr_text_result", Level::DEBUG),
            (json!({"ok": true, "error_kind": "no_text"}), "ocr_text_result", Level::DEBUG),
            (json!({"ok": true}), "ocr_response_invalid", Level::ERROR),
            (json!({"ok": false, "error_kind": "cancelled"}), "ocr_request_cancelled", Level::INFO),
            (json!({"ok": false, "error_kind": "process_exited", "error": "private-ocr-text"}), "ocr_request_failed", Level::ERROR),
            (json!({"ok": false, "error_kind": "asset_invalid", "error": "private-ocr-text"}), "ocr_request_failed", Level::ERROR),
        ] {
            let is_exit = wire["error_kind"] == "process_exited";
            let mut wire = Some(wire);
            let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"),
                |_: &Path, _: Value, _: Duration, _: &AtomicBool| {
                    wire.take().ok_or_else(|| "请求不得重复提交".to_owned())
                });
            let (result, events) = capture(|| client.recognize(SnapshotImage::encode(b"private-ocr-text"), &AtomicBool::new(false)));
            let event = events.iter().find(|record| record.field("event") == Some(observed))
                .expect("诊断必须区分请求终态");
            assert_eq!(event.level(), severity);
            assert!(!events.iter().any(|record| record.contains("private-ocr-text")));
            if observed == "ocr_request_failed" {
                let error = result.as_ref().expect_err("引擎失败必须传给调用方");
                assert_eq!(event.field("error_type"), Some(error.diagnostic_kind()));
                assert_eq!(is_exit, matches!(error, ClientError::ProcessExited(_)));
            } else if observed == "ocr_text_result" {
                assert_eq!(event.field("result"), Some("empty"));
                assert_eq!(result.ok(), Some(None));
            } else if observed == "ocr_response_invalid" {
                assert!(matches!(result, Err(ClientError::Io(_))));
            }
        }
        let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"), |_: &Path, _: Value, _: Duration, _: &AtomicBool| {
            Ok(json!({"ok": true, "state": "ready"}))
        });
        let (state, events) = capture(|| client.snapshot_state());
        assert_eq!(state.ok(), Some(SnapshotState::Ready));
        assert!(events.iter().any(|record|
            record.field("event") == Some("ocr_snapshot_state")
                && record.field("result") == Some("ready")));
    }

    #[test]
    fn recognition_preserves_binary_image_and_text_over_the_wire() {
        let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"),
            |root: &Path, payload: Value, _: Duration, _: &AtomicBool| {
                assert_eq!(root, Path::new("isolated-model"));
                assert_eq!(payload["command"], "ocr_snapshot");
                assert_eq!(payload["image_base64"], "iVBORwD/");
                assert!(payload["diagnostic_id"].as_str().is_some_and(|id| !id.is_empty()));
                Ok(json!({"ok": true, "text": "  第一行\n第二行\n"}))
            });
        let text = client.recognize(SnapshotImage::encode(&[0x89, b'P', b'N', b'G', 0, 0xff]), &AtomicBool::new(false));
        assert_eq!(text.ok(), Some(Some("  第一行\n第二行\n".to_owned())));
    }

    #[test]
    fn terminal_failures_survive_cancel_but_successful_text_does_not() {
        for (result, expected) in [
            (Ok(json!({"ok": true, "text": "晚到的结果"})), "cancelled"),
            (Ok(json!({"ok": false, "error_kind": "process_exited"})), "process_exited"),
            (Ok(json!({"ok": false, "error_kind": "asset_invalid"})), "asset_invalid"),
            (Err("Xberg 请求已超时".to_owned()), "timeout"),
            (Err("管道已关闭".to_owned()), "communication"),
        ] {
            let cancel = AtomicBool::new(false);
            let mut result = Some(result);
            let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"),
                |_: &Path, _: Value, _: Duration, cancel: &AtomicBool| {
                    cancel.store(true, Ordering::Release);
                    result.take().unwrap_or_else(|| Err("请求不得重复提交".to_owned()))
                });
            let error = client.recognize(SnapshotImage::encode(b"png"), &cancel)
                .expect_err("不应显示已取消的文字或将失败伪装为成功");
            assert_eq!(error.diagnostic_kind(), expected);
        }
    }

    #[test]
    fn state_query_distinguishes_model_error_from_failed_request() {
        let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"), |_: &Path, request: Value, timeout: Duration, cancel: &AtomicBool| {
            assert_eq!(request["command"], "snapshot_state");
            assert!(request.get("image_base64").is_none());
            assert_eq!(timeout, Duration::from_secs(600));
            assert!(!cancel.load(Ordering::Acquire));
            Ok(json!({"ok": true, "state": "error", "error": "模型加载失败"}))
        });
        assert_eq!(client.snapshot_state().ok(), Some(SnapshotState::Error("模型加载失败".to_owned())));

        let mut client = SharedXbergClient::with_transport(Path::new("isolated-model"),
            |_: &Path, _: Value, _: Duration, _: &AtomicBool| {
                Ok(json!({"ok": false, "error_kind": "cancelled"}))
            });
        let error = client.snapshot_state().expect_err("请求未到达模型状态查询");
        assert!(matches!(error, ClientError::Cancelled));
    }

    #[test]
    fn preserves_asset_invalid_response_kind() {
        let error = classify_backend_response(&json!({
            "ok": false,
            "error_kind": "asset_invalid",
            "error": "snapshot model asset missing"
        }))
        .expect("失败响应必须分类");
        assert!(matches!(
            error,
            ClientError::Backend {
                kind: Some(kind),
                ..
            } if kind == "asset_invalid"
        ));
    }

    #[test]
    fn classifies_structured_timeout_response() {
        let error = classify_backend_response(&json!({
            "ok": false,
            "error_kind": "timeout",
            "error": "当前截图请求超时"
        }))
        .expect("失败响应必须分类");
        assert!(matches!(error, ClientError::Timeout));
    }

    #[test]
    fn classifies_runtime_process_and_timeout_errors() {
        assert!(matches!(
            classify_runtime_error("Xberg 请求已超时".into()),
            ClientError::Timeout
        ));
        assert!(matches!(
            classify_runtime_error("共享 Xberg 进程已退出".into()),
            ClientError::ProcessExited(None)
        ));
    }

    // 覆盖 XB-07：运行时连接和提交前的期限耗尽同样是超时，不是通信失败。
    #[test]
    fn classifies_runtime_deadline_expiry_as_timeout() {
        for message in [
            "共享 Xberg 代理连接期限已到",
            "共享 Xberg 请求期限已到",
            "Xberg 请求期限已到，未提交推理",
        ] {
            assert!(
                matches!(classify_runtime_error(message.into()), ClientError::Timeout),
                "期限耗尽必须归入超时：{message}"
            );
        }
    }

    // 覆盖 XB-07 / XB-17：本地响应线程退出只证明通信失败，不证明引擎死亡。
    #[test]
    fn response_thread_exit_is_not_engine_process_exit() {
        assert!(matches!(
            classify_runtime_error("共享 Xberg 响应线程退出".into()),
            ClientError::Io(_)
        ));
    }

    // 覆盖 S8-03：请求入口即取消时，传输层错误文案是「请求已取消」（不含
    // 超时字样）——必须归入取消分类，不得落入 Io 按通信失败处置（那会把
    // 用户取消降级成错误并触发模型降级）。
    #[test]
    fn entry_cancel_message_classifies_as_cancelled() {
        assert!(
            matches!(
                classify_runtime_error("请求已取消".into()),
                ClientError::Cancelled
            ),
            "「请求已取消」必须归入取消分类（S8-03：取消优先于通信分类）"
        );
    }

    // 终态错误分类不由本地取消意图改写；尤其引擎死亡不能伪装为协作取消。
    #[test]
    fn terminal_errors_preserve_failure_kind() {
        for (kind, expected) in [
            ("timeout", "timeout"),
            ("process_exited", "process_exited"),
            ("cancelled", "cancelled"),
            ("internal", "internal"),
        ] {
            let error = classify_backend_response(&json!({
                "ok": false,
                "error_kind": kind,
                "error": "协议终态"
            }))
            .expect("失败终态必须保留分类");
            assert_eq!(error.diagnostic_kind(), expected);
        }
        assert!(matches!(
            classify_runtime_error("管道断开".into()),
            ClientError::Io(_)
        ));
    }

    #[test]
    fn backend_response_classification_covers_ok_and_kind_aliases() {
        assert!(classify_backend_response(&json!({"ok": true})).is_none());
        let cancelled = classify_backend_response(&json!({
            "ok": false, "error_kind": "cancelled", "error": "已取消"
        }))
        .expect("cancelled 必须分类");
        assert!(matches!(cancelled, ClientError::Cancelled));
        for kind in ["timeout", "timed_out"] {
            let error = classify_backend_response(&json!({
                "ok": false, "error_kind": kind, "error": "超时"
            }))
            .expect("超时别名必须分类");
            assert!(matches!(error, ClientError::Timeout), "kind={kind}");
        }
        let exited = classify_backend_response(&json!({
            "ok": false, "error_kind": "process_exited", "error": "已退出"
        }))
        .expect("process_exited 必须分类");
        assert!(matches!(exited, ClientError::ProcessExited(None)));
        // 缺 error 文案时用默认摘要，kind 缺失保留 Backend 的 None。
        let bare = classify_backend_response(&json!({"ok": false})).expect("失败响应必须分类");
        assert!(matches!(
            bare,
            ClientError::Backend { message, kind: None }
                if message == "共享 Xberg 请求失败"
        ));
    }

    #[test]
    fn runtime_error_classification_covers_english_and_cancel_priority() {
        assert!(matches!(
            classify_runtime_error("request TIMEOUT exceeded".into()),
            ClientError::Timeout
        ));
        assert!(matches!(
            classify_runtime_error("request timed out".into()),
            ClientError::Timeout
        ));
        assert!(matches!(
            classify_runtime_error("engine Process Exited".into()),
            ClientError::ProcessExited(None)
        ));
        // 「请求已取消」优先于同一消息中的超时字样。
        assert!(matches!(
            classify_runtime_error("请求已取消（此前请求超时）".into()),
            ClientError::Cancelled
        ));
    }

    #[test]
    fn client_error_display_and_diagnostic_kind_cover_every_variant() {
        assert_eq!(ClientError::Cancelled.to_string(), "用户取消识别");
        assert_eq!(
            ClientError::Backend {
                message: "m".into(),
                kind: None
            }
            .to_string(),
            "m"
        );
        assert!(ClientError::Timeout.to_string().contains("超时"));
        assert!(ClientError::ProcessExited(Some(3))
            .to_string()
            .contains("退出码 3"));
        assert_eq!(
            ClientError::ProcessExited(None).to_string(),
            "推理子进程已退出"
        );
        assert!(ClientError::Io("pipe closed".into())
            .to_string()
            .contains("pipe closed"));
        for (error, expected) in [
            (ClientError::Cancelled, "cancelled"),
            (ClientError::Timeout, "timeout"),
            (ClientError::ProcessExited(None), "process_exited"),
            (ClientError::Io("x".into()), "communication"),
        ] {
            assert_eq!(error.diagnostic_kind(), expected);
        }
        for (kind, expected) in [
            ("asset_invalid", "asset_invalid"),
            ("input_invalid", "input_invalid"),
            ("internal", "internal"),
            ("shared_runtime", "shared_runtime"),
            ("other_kind", "backend"),
        ] {
            let error = ClientError::Backend {
                message: "m".into(),
                kind: Some(kind.to_string()),
            };
            assert_eq!(error.diagnostic_kind(), expected, "kind={kind}");
        }
        let no_kind = ClientError::Backend {
            message: "m".into(),
            kind: None,
        };
        assert_eq!(no_kind.diagnostic_kind(), "backend");
    }

    #[test]
    fn snapshot_state_strings_and_response_parsing() {
        assert_eq!(SnapshotState::Uninitialized.as_str(), "uninitialized");
        assert_eq!(SnapshotState::Loading.as_str(), "loading");
        assert_eq!(SnapshotState::Ready.as_str(), "ready");
        assert_eq!(SnapshotState::Error("x".into()).as_str(), "error");
        assert_eq!(
            parse_snapshot_state(&json!({"state": "ready"})),
            SnapshotState::Ready
        );
        assert_eq!(
            parse_snapshot_state(&json!({"state": "loading"})),
            SnapshotState::Loading
        );
        assert_eq!(
            parse_snapshot_state(&json!({"state": "uninitialized"})),
            SnapshotState::Uninitialized
        );
        assert_eq!(
            parse_snapshot_state(&json!({"state": "broken", "error": "加载失败"})),
            SnapshotState::Error("加载失败".into())
        );
        assert_eq!(
            parse_snapshot_state(&json!({})),
            SnapshotState::Error("未知截图模型状态".into())
        );
    }

    #[test]
    fn recognize_response_parsing_normalizes_empty_and_missing_text() {
        assert_eq!(
            parse_recognize_response(&json!({"ok": true, "error_kind": "no_text"})).ok(),
            Some(None)
        );
        assert_eq!(
            parse_recognize_response(&json!({"ok": true, "text": "  \n"})).ok(),
            Some(None)
        );
        assert_eq!(
            parse_recognize_response(&json!({"ok": true, "text": "识别文本"})).ok(),
            Some(Some("识别文本".to_string()))
        );
        let missing = parse_recognize_response(&json!({"ok": true}))
            .expect_err("缺少 text 字段必须报错");
        assert!(matches!(missing, ClientError::Io(message) if message.contains("text")));
    }
}
