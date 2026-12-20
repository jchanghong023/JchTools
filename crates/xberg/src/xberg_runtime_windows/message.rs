use super::MAX_MESSAGE_BYTES;
use serde_json::Value;
use std::io::{BufRead, Write};

const MAX_RESPONSE_ID_BYTES: usize = 4096;

#[derive(Debug)]
pub(super) enum BoundedLine {
    Complete(Vec<u8>),
    Oversized { id: Option<String>, bytes: u64 },
}

#[derive(Clone, Copy)]
enum CapturedString {
    Key,
    IdValue,
}

/// 在排空超限行时只保留顶层 `id`，不依赖字段顺序，也不把嵌套对象中的
/// 同名字段误认为请求 ID。字符串按 JSON 转义规则扫描，正文永不进入日志。
// 各布尔状态对应 JSON 层级、转义、键和值的独立词法条件。
#[allow(clippy::struct_excessive_bools)]
pub(super) struct ResponseIdScanner {
    depth: usize,
    in_string: bool,
    escaped: bool,
    expecting_key: bool,
    key_complete: bool,
    expecting_value: bool,
    pending_id: bool,
    capture: Option<(CapturedString, Vec<u8>, bool)>,
    pub(super) id: Option<String>,
}

impl ResponseIdScanner {
    pub(super) fn new() -> Self {
        Self {
            depth: 0,
            in_string: false,
            escaped: false,
            expecting_key: false,
            key_complete: false,
            expecting_value: false,
            pending_id: false,
            capture: None,
            id: None,
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.feed_byte(byte);
        }
    }

    fn feed_byte(&mut self, byte: u8) {
        if self.in_string {
            if self.escaped {
                self.push_captured(byte);
                self.escaped = false;
                return;
            }
            if byte == b'\\' {
                self.push_captured(byte);
                self.escaped = true;
                return;
            }
            if byte == b'"' {
                self.push_captured(byte);
                self.finish_string();
                self.in_string = false;
                return;
            }
            self.push_captured(byte);
            return;
        }

        match byte {
            b'{' => {
                if self.depth == 1 && self.expecting_value {
                    self.expecting_value = false;
                    self.pending_id = false;
                }
                self.depth = self.depth.saturating_add(1);
                if self.depth == 1 {
                    self.expecting_key = true;
                    self.key_complete = false;
                    self.expecting_value = false;
                    self.pending_id = false;
                }
            }
            b'}' => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth == 0 {
                    self.expecting_key = false;
                    self.expecting_value = false;
                    self.pending_id = false;
                }
            }
            b'[' => {
                if self.depth == 1 && self.expecting_value {
                    self.expecting_value = false;
                    self.pending_id = false;
                }
                self.depth = self.depth.saturating_add(1);
            }
            b']' => self.depth = self.depth.saturating_sub(1),
            b',' if self.depth == 1 => {
                self.expecting_key = true;
                self.key_complete = false;
                self.expecting_value = false;
                self.pending_id = false;
            }
            b':' if self.depth == 1 && self.key_complete => {
                self.expecting_key = false;
                self.expecting_value = true;
            }
            b'"' if self.depth == 1 && self.expecting_key => {
                self.in_string = true;
                self.escaped = false;
                self.capture = Some((CapturedString::Key, vec![b'"'], false));
            }
            b'"' if self.depth == 1 && self.expecting_value && self.pending_id => {
                self.in_string = true;
                self.escaped = false;
                self.capture = Some((CapturedString::IdValue, vec![b'"'], false));
            }
            b'"' => {
                // 非 ID 字符串也必须按字符串跳过，正文中的括号和逗号
                // 不能改变 JSON 层级或被当作顶层字段。
                self.in_string = true;
                self.escaped = false;
                self.capture = None;
                if self.depth == 1 && self.expecting_value {
                    self.expecting_value = false;
                    self.pending_id = false;
                }
            }
            byte if self.depth == 1 && self.expecting_value && !byte.is_ascii_whitespace() => {
                self.expecting_value = false;
                self.pending_id = false;
            }
            _ => {}
        }
    }

    fn push_captured(&mut self, byte: u8) {
        if let Some((_, bytes, overflowed)) = self.capture.as_mut() {
            if bytes.len() < MAX_RESPONSE_ID_BYTES {
                bytes.push(byte);
            } else {
                *overflowed = true;
            }
        }
    }

    fn finish_string(&mut self) {
        let Some((kind, bytes, overflowed)) = self.capture.take() else {
            return;
        };
        if overflowed {
            if matches!(kind, CapturedString::Key) {
                self.key_complete = true;
                self.pending_id = false;
            }
            return;
        }
        match kind {
            CapturedString::Key => {
                self.key_complete = true;
                self.pending_id =
                    serde_json::from_slice::<String>(&bytes).is_ok_and(|key| key == "id");
            }
            CapturedString::IdValue => {
                self.id = serde_json::from_slice(&bytes).ok();
                self.expecting_value = false;
            }
        }
    }
}

/// 逐块读取一行；超过上限后继续排空该行，但不再保留正文，避免一条异常
/// 响应把代理一次性推到无界内存。只有上限以内的行才交给 serde_json 解码。
pub(super) fn read_bounded_line(
    reader: &mut impl BufRead,
    limit: u64,
) -> Result<BoundedLine, String> {
    let mut data = Vec::new();
    let mut id_scanner = ResponseIdScanner::new();
    let mut total = 0u64;
    let mut oversized = false;
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|e| format!("共享 Xberg 读取失败：{e}"))?;
        if chunk.is_empty() {
            return Err("共享 Xberg 响应中断或缺少换行".into());
        }
        let consumed = chunk
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(chunk.len(), |index| index + 1);
        let part = &chunk[..consumed];
        total = total.saturating_add(part.len() as u64);
        id_scanner.feed(part);
        if !oversized {
            if total <= limit {
                data.extend_from_slice(part);
            } else {
                oversized = true;
                data.clear();
                data.shrink_to_fit();
            }
        }
        let ended = part.last() == Some(&b'\n');
        reader.consume(consumed);
        if ended {
            return if oversized {
                Ok(BoundedLine::Oversized {
                    id: id_scanner.id,
                    bytes: total,
                })
            } else {
                Ok(BoundedLine::Complete(data))
            };
        }
    }
}

pub(super) fn read_json(reader: &mut impl BufRead) -> Result<Value, String> {
    read_json_with_limit(reader, MAX_MESSAGE_BYTES)
}

// 读写两端的消息上限都约束 JSON 正文，不包括终止换行。
fn read_json_frame(reader: &mut impl BufRead, limit: u64) -> Result<BoundedLine, String> {
    read_bounded_line(reader, limit.saturating_add(1))
}

fn read_json_with_limit(reader: &mut impl BufRead, limit: u64) -> Result<Value, String> {
    let line = read_json_frame(reader, limit).inspect_err(|_| {
        tracing::warn!(
            event = "xberg_message_read_failed",
            stage = "read",
            "共享管道消息读取失败"
        );
    })?;
    match line {
        BoundedLine::Complete(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            tracing::warn!(
                event = "xberg_message_decode_failed",
                stage = "decode",
                bytes = bytes.len(),
                "共享管道消息不是有效 JSON"
            );
            "共享 Xberg 返回了无效 JSON".into()
        }),
        BoundedLine::Oversized { bytes, .. } => {
            tracing::warn!(
                event = "xberg_message_read_failed",
                stage = "message_limit",
                bytes,
                "共享管道消息超过上限"
            );
            Err(format!("共享 Xberg 响应超过消息上限（{bytes} 字节）"))
        }
    }
}

#[derive(Debug)]
pub(super) enum EngineResponse {
    Closed,
    Json(Value),
    Oversized { id: Option<String>, bytes: u64 },
}

pub(super) fn read_engine_response(reader: &mut impl BufRead) -> Result<EngineResponse, String> {
    read_engine_response_with_limit(reader, MAX_MESSAGE_BYTES)
}

pub(super) fn read_engine_response_with_limit(
    reader: &mut impl BufRead,
    limit: u64,
) -> Result<EngineResponse, String> {
    // 只在两条消息之间识别正常 EOF。读到半行后断开仍由行读取器报错。
    if reader
        .fill_buf()
        .map_err(|e| format!("共享 Xberg 读取失败：{e}"))?
        .is_empty()
    {
        return Ok(EngineResponse::Closed);
    }
    match read_json_frame(reader, limit)? {
        BoundedLine::Complete(bytes) => serde_json::from_slice(&bytes)
            .map(EngineResponse::Json)
            .map_err(|_| "共享 Xberg 返回了无效 JSON".into()),
        BoundedLine::Oversized { id, bytes } => Ok(EngineResponse::Oversized { id, bytes }),
    }
}
pub(super) fn write_json(writer: &mut impl Write, value: &impl serde::Serialize) -> Result<(), String> {
    write_json_with_limit(writer, value, MAX_MESSAGE_BYTES)
}

pub(super) fn write_json_checked(
    writer: &mut impl Write,
    value: &impl serde::Serialize,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    write_json_frame(writer, value, MAX_MESSAGE_BYTES, before_write)
}

fn write_json_with_limit(
    writer: &mut impl Write,
    value: &impl serde::Serialize,
    limit: u64,
) -> Result<(), String> {
    write_json_frame(writer, value, limit, || Ok(()))
}

fn write_json_frame(
    writer: &mut impl Write,
    value: &impl serde::Serialize,
    limit: u64,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| {
        tracing::warn!(
            event = "xberg_message_write_failed",
            stage = "encode",
            "共享管道消息编码失败"
        );
        e.to_string()
    })?;
    if bytes.len() as u64 > limit {
        tracing::warn!(
            event = "xberg_message_write_failed",
            stage = "message_limit",
            bytes = bytes.len(),
            "共享管道待发送消息超过上限"
        );
        return Err("Xberg 请求超过消息上限".into());
    }
    bytes.push(b'\n');
    before_write()?;
    writer
        .write_all(&bytes)
        .and_then(|()| writer.flush())
        .map_err(|e| {
            tracing::warn!(
                event = "xberg_message_write_failed",
                stage = "write_or_flush",
                error_code = e.raw_os_error(),
                "共享管道消息写入或刷新失败"
            );
            format!("共享 Xberg 写入失败：{e}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::BufReader;

    #[test]
    fn oversized_client_response_errors_without_losing_next_response() {
        let data = b"{\"id\":\"first\",\"payload\":\"too long\"}\n{\"ok\":true}\n";
        let mut reader = BufReader::with_capacity(3, &data[..]);
        let error = read_json_with_limit(&mut reader, 12).unwrap_err();
        assert!(error.contains("超过消息上限"));
        assert_eq!(
            read_json_with_limit(&mut reader, 12).unwrap(),
            json!({"ok":true})
        );
    }

    #[test]
    fn oversized_engine_response_retains_only_top_level_route() {
        let data = b"{\"body\":{\"id\":\"unrelated\"},\"id\":\"job-7\"}\n{\"id\":\"job-8\"}\n";
        let mut reader = BufReader::with_capacity(3, &data[..]);
        let EngineResponse::Oversized { id, bytes } =
            read_engine_response_with_limit(&mut reader, 16).unwrap()
        else {
            panic!("超限不得返回正文");
        };
        assert_eq!(id.as_deref(), Some("job-7"));
        assert_eq!(
            bytes as usize,
            data.iter().position(|b| *b == b'\n').unwrap() + 1
        );
        let EngineResponse::Json(value) = read_engine_response_with_limit(&mut reader, 16).unwrap()
        else {
            panic!("下一行不得被上一行吞并");
        };
        assert_eq!(value["id"], "job-8");
    }

    #[test]
    fn json_body_at_limit_round_trips_but_one_more_byte_is_refused() {
        let exact = json!({"id":"abcd"});
        let over = json!({"id":"abcde"});
        let limit = serde_json::to_vec(&exact).unwrap().len() as u64;
        let mut wire = Vec::new();
        write_json_with_limit(&mut wire, &exact, limit).unwrap();
        assert_eq!(wire.len() as u64, limit + 1);
        assert_eq!(
            read_json_with_limit(&mut wire.as_slice(), limit).unwrap(),
            exact
        );
        assert!(matches!(
            read_engine_response_with_limit(&mut wire.as_slice(), limit).unwrap(),
            EngineResponse::Json(value) if value == exact
        ));

        assert_eq!(wire.pop(), Some(b'\n'));
        assert!(read_json_with_limit(&mut wire.as_slice(), limit)
            .unwrap_err()
            .contains("缺少换行"));
        assert!(read_engine_response_with_limit(&mut wire.as_slice(), limit)
            .unwrap_err()
            .contains("缺少换行"));

        wire.clear();
        assert!(write_json_with_limit(&mut wire, &over, limit)
            .unwrap_err()
            .contains("超过消息上限"));
        assert!(wire.is_empty());
        write_json_with_limit(&mut wire, &over, limit + 1).unwrap();
        assert!(read_json_with_limit(&mut wire.as_slice(), limit)
            .unwrap_err()
            .contains("超过消息上限"));
        assert!(matches!(
            read_engine_response_with_limit(&mut wire.as_slice(), limit).unwrap(),
            EngineResponse::Oversized { id: Some(id), .. } if id == "abcde"
        ));
        assert_eq!(wire.pop(), Some(b'\n'));
        assert!(read_json_with_limit(&mut wire.as_slice(), limit).is_err());
    }

    #[test]
    fn oversized_outbound_request_writes_no_partial_frame() {
        let mut wire = Vec::new();
        let error = write_json_with_limit(&mut wire, &json!({"id":"private"}), 10).unwrap_err();
        assert!(error.contains("超过消息上限"));
        assert!(wire.is_empty(), "不能把截断请求写入共享管道");
        write_json_with_limit(&mut wire, &json!({"id":"ok"}), 13).unwrap();
        assert_eq!(
            read_json_with_limit(&mut wire.as_slice(), 13).unwrap()["id"],
            "ok"
        );
    }

    #[test]
    fn protocol_errors_report_the_stage_without_raw_message_content() {
        use super::super::super::test_diagnostics::capture;

        let (_, events) = capture(|| {
            assert!(read_json_with_limit(&mut &b"private-broken-json\n"[..], 64).is_err());
            assert!(read_json_with_limit(&mut &b"private-no-newline"[..], 64).is_err());
            assert!(read_json_with_limit(&mut &b"\"private-oversized\"\n"[..], 4).is_err());
            assert!(write_json_with_limit(&mut Vec::new(), &json!("private-rejected"), 4).is_err());
        });
        for expected in ["read", "decode", "message_limit"] {
            assert!(events
                .iter()
                .any(|fields| { fields.get("stage").is_some_and(|stage| stage == expected) }));
        }
        assert!(events
            .iter()
            .flat_map(|event| event.values())
            .all(|field| !field.contains("private-")));
    }

    #[test]
    fn flush_failure_is_not_reported_as_delivered() {
        struct Buffered(Vec<u8>);
        impl Write for Buffered {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "peer disconnected during flush",
                ))
            }
        }
        let mut io = Buffered(Vec::new());
        let error = write_json(&mut io, &json!({"id":"flush"})).unwrap_err();
        assert!(error.contains("peer disconnected during flush"), "{error}");
        assert_eq!(read_json(&mut io.0.as_slice()).unwrap()["id"], "flush");
    }
}
