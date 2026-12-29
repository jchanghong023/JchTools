//! Windows 平台层离线单元测试：全部以内存流、临时文件与合成 JSON 运行，
//! 不创建命名管道、不启动子进程、不读写真实状态目录或真实安装目录。
use super::background::*;
use super::client::*;
use super::deadline::IoDeadline;
use super::engine::*;
use super::message::*;
use super::server::*;
use super::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

fn make_pending(
    entries: &[(&str, Option<&'static str>)],
) -> (Pending, HashMap<String, mpsc::Receiver<Value>>) {
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let mut receivers = HashMap::new();
    for &(id, lane) in entries {
        let (sender, receiver) = mpsc::channel();
        pending.lock().expect("登记表锁应可用").insert(
            id.to_owned(),
            PendingRequest {
                sender: Some(sender),
                lane,
                span: tracing::Span::current(),
                started: Instant::now(),
                command: "extract",
                cancel_requested: false,
            },
        );
        receivers.insert(id.to_owned(), receiver);
    }
    (pending, receivers)
}

fn poison_pending(pending: &Pending) {
    let shared = Arc::clone(pending);
    let handle = std::thread::spawn(move || {
        let _guard = shared.lock().expect("上锁后故意污染");
        panic!("synthetic poison");
    });
    assert!(handle.join().is_err(), "污染线程应异常结束");
    assert!(pending.lock().is_err(), "登记表锁应已污染");
}

struct SharedSink(Arc<Mutex<Vec<u8>>>);

impl Write for SharedSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("汇聚锁应可用")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "synthetic write failure",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct ChunkedReader {
    data: Vec<u8>,
    position: usize,
    chunk: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        let available = &self.data[self.position..];
        let count = available.len().min(self.chunk).min(output.len());
        output[..count].copy_from_slice(&available[..count]);
        self.position += count;
        Ok(count)
    }
}

impl BufRead for ChunkedReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        let end = (self.position + self.chunk).min(self.data.len());
        Ok(&self.data[self.position..end])
    }

    fn consume(&mut self, amount: usize) {
        self.position = (self.position + amount).min(self.data.len());
    }
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _output: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "synthetic read failure",
        ))
    }
}

impl BufRead for FailingReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "synthetic read failure",
        ))
    }

    fn consume(&mut self, _amount: usize) {}
}

// ---------------------------------------------------------------------------
// message：有界行读取、JSON 读写与响应 ID 扫描
// ---------------------------------------------------------------------------

#[test]
fn bounded_line_complete_eof_and_missing_newline() {
    let mut input = Cursor::new(b"abc\n".to_vec());
    match read_bounded_line(&mut input, 16).expect("完整行应读出") {
        BoundedLine::Complete(bytes) => assert_eq!(bytes, b"abc\n"),
        BoundedLine::Oversized { .. } => panic!("短行不应超限"),
    }
    let mut empty = Cursor::new(Vec::new());
    let error = read_bounded_line(&mut empty, 16).expect_err("空输入应失败");
    assert!(error.contains("中断或缺少换行"), "{error}");
    let mut partial = Cursor::new(b"abc".to_vec());
    let error = read_bounded_line(&mut partial, 16).expect_err("无换行半行应失败");
    assert!(error.contains("中断或缺少换行"), "{error}");
}

#[test]
fn bounded_line_limit_boundary_drains_and_resynchronizes() {
    let mut exact = Cursor::new(b"12345\n".to_vec());
    match read_bounded_line(&mut exact, 6).expect("恰达上限应完整") {
        BoundedLine::Complete(bytes) => assert_eq!(bytes, b"12345\n"),
        BoundedLine::Oversized { .. } => panic!("恰达上限不应超限"),
    }
    let mut input = Cursor::new(
        br#"{"document":{"nested":{"id":"fake"},"content":"0123456789"},"id":"document-1"}
{"id":"snapshot-1","ok":true}
"#
        .to_vec(),
    );
    match read_bounded_line(&mut input, 16).expect("第一行应能排空") {
        BoundedLine::Oversized { id, bytes } => {
            assert!(bytes > 16);
            assert_eq!(id.as_deref(), Some("document-1"));
        }
        BoundedLine::Complete(_) => panic!("超限行不应保留完整正文"),
    }
    match read_bounded_line(&mut input, MAX_MESSAGE_BYTES).expect("下一行应保持同步") {
        BoundedLine::Complete(bytes) => {
            let response: Value = serde_json::from_slice(&bytes).expect("第二行 JSON 完整");
            assert_eq!(response["id"], "snapshot-1");
        }
        BoundedLine::Oversized { .. } => panic!("第二行不应超限"),
    }
}

#[test]
fn bounded_line_chunked_reader_and_io_failure() {
    let mut reader = ChunkedReader {
        data: b"{\"id\":\"chunked-1\",\"document\":\"0123456789\"}\n".to_vec(),
        position: 0,
        chunk: 1,
    };
    match read_bounded_line(&mut reader, 8).expect("逐字节读取应能排空") {
        BoundedLine::Oversized { id, bytes } => {
            assert_eq!(id.as_deref(), Some("chunked-1"));
            assert!(bytes > 8);
        }
        BoundedLine::Complete(_) => panic!("应按上限排空"),
    }
    let error = read_bounded_line(&mut FailingReader, 16).expect_err("读失败应报错");
    assert!(error.contains("读取失败"), "{error}");
}

#[test]
fn read_json_and_engine_response_variants() {
    let mut cursor = Cursor::new(b"{\"ok\":true,\"id\":\"a\"}\n".to_vec());
    assert_eq!(
        read_json(&mut cursor).expect("合法 JSON 应解析"),
        json!({"ok":true,"id":"a"})
    );
    let mut invalid = Cursor::new(b"{oops}\n".to_vec());
    let error = read_json(&mut invalid).expect_err("非法 JSON 应失败");
    assert!(error.contains("无效 JSON"), "{error}");

    let mut empty = Cursor::new(Vec::new());
    assert!(matches!(
        read_engine_response(&mut empty).expect("两条消息之间的 EOF 是正常关闭"),
        EngineResponse::Closed
    ));
    let mut valid = Cursor::new(b"{\"id\":\"e1\",\"ok\":true}\n".to_vec());
    match read_engine_response(&mut valid).expect("合法引擎行应解析") {
        EngineResponse::Json(value) => assert_eq!(value["id"], "e1"),
        _ => panic!("应得 Json 变体"),
    }
    let mut bad = Cursor::new(b"not-json\n".to_vec());
    let error = read_engine_response(&mut bad).expect_err("非法引擎行应失败");
    assert!(error.contains("无效 JSON"), "{error}");
    let mut partial = Cursor::new(b"{\"id\":\"e2\"".to_vec());
    let error = read_engine_response(&mut partial).expect_err("半行断开应失败");
    assert!(error.contains("中断或缺少换行"), "{error}");
}

#[test]
fn write_json_roundtrip_and_write_failure() {
    let mut output: Vec<u8> = Vec::new();
    let value = json!({"id":"w1","text":"正文"});
    write_json(&mut output, &value).expect("内存写入应成功");
    assert_eq!(output.last(), Some(&b'\n'));
    assert_eq!(
        serde_json::from_slice::<Value>(&output).expect("写出内容应可解析"),
        value
    );
    let error = write_json(&mut FailingWriter, &value).expect_err("写入失败应报错");
    assert!(error.contains("写入失败"), "{error}");
}

#[test]
fn response_id_scanner_honors_json_escapes_and_depth() {
    let mut scanner = ResponseIdScanner::new();
    scanner.feed(br#"{"document":{"id":"fake","text":"quote \"id\": fake"},"id":"real-\u0031"}"#);
    assert_eq!(scanner.id.as_deref(), Some("real-1"));
}

#[test]
fn response_id_scanner_ignores_structural_characters_inside_payload_strings() {
    let mut scanner = ResponseIdScanner::new();
    scanner.feed(br#"{"document":{"text":"}], {\"id\":\"fake\"}"},"note":"{,}","id":"real"}"#);
    assert_eq!(scanner.id.as_deref(), Some("real"));
}

#[test]
fn response_id_scanner_unicode_key_split_escape_and_non_string_values() {
    let mut unicode_key = ResponseIdScanner::new();
    unicode_key.feed(br#"{"i\u0064":"u1"}"#);
    assert_eq!(unicode_key.id.as_deref(), Some("u1"));

    let mut split = ResponseIdScanner::new();
    split.feed(br#"{"id":"a\"#);
    split.feed(br#""b"}"#);
    assert_eq!(split.id.as_deref(), Some("a\"b"));

    let mut numeric = ResponseIdScanner::new();
    numeric.feed(br#"{"id":123,"other":1}"#);
    assert_eq!(numeric.id, None);

    let mut object_value = ResponseIdScanner::new();
    object_value.feed(br#"{"id":{"id":"fake"},"id":"real"}"#);
    assert_eq!(object_value.id.as_deref(), Some("real"));

    let mut array_value = ResponseIdScanner::new();
    array_value.feed(br#"{"id":["fake"],"id":"real2"}"#);
    assert_eq!(array_value.id.as_deref(), Some("real2"));
}

#[test]
fn response_id_scanner_overflow_discards_only_the_oversized_string() {
    let long = "x".repeat(5000);
    let mut oversized_value = ResponseIdScanner::new();
    oversized_value.feed(format!(r#"{{"id":"{long}","ok":true}}"#).as_bytes());
    assert_eq!(oversized_value.id, None);

    let mut oversized_key = ResponseIdScanner::new();
    oversized_key.feed(format!(r#"{{"{long}":1,"id":"real"}}"#).as_bytes());
    assert_eq!(oversized_key.id.as_deref(), Some("real"));

    let mut unterminated = ResponseIdScanner::new();
    unterminated.feed(br#"{"id":"never-finished"#);
    assert_eq!(unterminated.id, None);
}

// ---------------------------------------------------------------------------
// engine：性能目录、转发裁剪、登记、读写线程与在途终态
// ---------------------------------------------------------------------------

#[test]
fn engine_restarts_reserve_distinct_performance_directories() {
    let temporary = tempfile::tempdir().expect("创建隔离状态目录");
    let first = create_engine_perf_directory(temporary.path()).expect("首次目录必须可创建");
    let first_log = first.join("perf.log.2026-10-17");
    std::fs::write(&first_log, b"first engine marker").expect("首份性能日志必须可写");
    let second = create_engine_perf_directory(temporary.path()).expect("重启目录必须可创建");
    assert_ne!(first, second);
    assert_eq!(
        first.parent(),
        Some(temporary.path().join("perf-logs/xberg").as_path())
    );
    assert_eq!(first.parent(), second.parent());
    assert_eq!(
        std::fs::read_dir(&second)
            .expect("新目录必须可读取")
            .count(),
        0
    );
    std::fs::write(second.join("perf.log.2026-10-17"), b"second engine marker")
        .expect("第二份性能日志必须可写");
    assert_eq!(
        std::fs::read(first_log).expect("首份性能日志必须可读取"),
        b"first engine marker"
    );
}

#[test]
fn unavailable_engine_performance_directory_is_not_reused() {
    let temporary = tempfile::tempdir().expect("创建隔离状态目录");
    let parent = temporary.path().join("perf-logs");
    std::fs::create_dir(&parent).expect("测试父目录必须可创建");
    let obstruction = parent.join("xberg");
    std::fs::write(&obstruction, b"existing shared bytes").expect("测试障碍必须可写");
    assert!(create_engine_perf_directory(temporary.path()).is_err());
    assert_eq!(
        std::fs::read(&obstruction).expect("测试障碍必须可读取"),
        b"existing shared bytes"
    );
}

#[test]
fn prune_keeps_product_fields_and_strips_heavy_fields_recursively() {
    let response = json!({
        "id": "r1",
        "ok": true,
        "document": {
            "content": "正文",
            "mime_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "images": [{"path": "image_0.png", "bytes": 12345}],
            "pages": [{"number": 1}],
            "tables": [{"rows": 2}],
            "processing_warnings": [{"source": "exif", "message": "no exif data found"}],
            "children": [{
                "path": "word/embeddings/nested.docx",
                "result": {
                    "content": "嵌入正文",
                    "images": [{"path": "image_1.png"}],
                    "pages": [1],
                    "processing_warnings": [{"source": "ocr", "message": "low confidence"}]
                }
            }]
        }
    });
    let document = prune_forwarded_document(response)["document"].clone();
    assert_eq!(document["content"], "正文");
    assert_eq!(document["children"][0]["result"]["content"], "嵌入正文");
    assert_eq!(
        document["processing_warnings"][0]["message"],
        "no exif data found"
    );
    assert_eq!(
        document["children"][0]["result"]["processing_warnings"][0]["source"],
        "ocr"
    );
    assert!(document.get("images").is_some());
    assert_eq!(document["images"][0]["path"], "image_0.png");
    assert!(document["children"][0]["result"].get("images").is_some());
    assert!(document.get("pages").is_none());
    assert!(document.get("tables").is_none());
    assert!(document["children"][0]["result"].get("pages").is_none());
    let media = prune_forwarded_document(json!({"id":"m1","ok":true,"markdown":"media"}));
    assert_eq!(media["markdown"], "media");
}

#[test]
fn prune_non_object_and_deep_documents() {
    let text = prune_forwarded_document(json!({"id":"t","document":"纯文本"}));
    assert_eq!(text["document"], "纯文本");
    let odd_children = prune_forwarded_document(json!({
        "document":{"content":"x","children":"not-array","pages":[1]}
    }));
    assert_eq!(odd_children["document"]["children"], "not-array");
    assert!(odd_children["document"].get("pages").is_none());
    let no_result = prune_forwarded_document(json!({
        "document":{"children":[{"path":"a.docx"}],"pages":[1]}
    }));
    assert_eq!(no_result["document"]["children"][0]["path"], "a.docx");
    assert!(no_result["document"].get("pages").is_none());

    fn nested(levels: usize) -> Value {
        let mut document = json!({"content":"leaf","pages":[1],"tables":[2]});
        for _ in 0..levels {
            document = json!({"content":"mid","pages":[1],"children":[{"result":document}]});
        }
        json!({"document": document})
    }
    let pruned = prune_forwarded_document(nested(12));
    assert!(pruned["document"].get("pages").is_none());
    // 超过防御深度后保持原样：最深层仍可见 pages。
    let mut cursor = &pruned["document"];
    for _ in 0..12 {
        cursor = &cursor["children"][0]["result"];
    }
    assert_eq!(cursor["pages"], json!([1]));
    assert_eq!(cursor["content"], "leaf");
}

#[test]
fn fail_pending_delivers_terminal_to_every_waiter() {
    let (pending, mut receivers) =
        make_pending(&[("first", Some("document")), ("second", Some("snapshot"))]);
    let broken = AtomicBool::new(false);
    fail_pending(&pending, &broken);
    assert!(broken.load(Ordering::Acquire));
    assert!(pending.lock().expect("登记表锁应可用").is_empty());
    for (id, receiver) in &mut receivers {
        let terminal = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("在途请求应收到失败终态");
        assert_eq!(terminal["id"], *id);
        assert_eq!(terminal["ok"], false);
        assert_eq!(terminal["error_kind"], "process_exited");
    }
    // 空表二次调用保持幂等且不阻塞。
    fail_pending(&pending, &broken);
}

#[test]
fn fail_pending_with_poisoned_lock_only_marks_broken() {
    let (pending, _receivers) = make_pending(&[("stuck", Some("document"))]);
    poison_pending(&pending);
    let broken = AtomicBool::new(false);
    fail_pending(&pending, &broken);
    assert!(broken.load(Ordering::Acquire));
}

#[test]
fn oversized_failure_delivery_locates_only_the_matching_request() {
    let (pending, mut receivers) = make_pending(&[("known", Some("document"))]);
    assert!(deliver_oversized_failure(
        &pending,
        42,
        Some("known".to_owned()),
        700,
    ));
    let terminal = receivers
        .remove("known")
        .expect("接收端应保留")
        .recv_timeout(Duration::from_secs(2))
        .expect("超限请求应收到终态");
    assert_eq!(terminal["error_kind"], "response_too_large");
    assert!(terminal["error"]
        .as_str()
        .expect("错误文案")
        .contains("700"));

    let (pending, _receivers) = make_pending(&[("waiting", Some("snapshot"))]);
    assert!(!deliver_oversized_failure(
        &pending,
        42,
        Some("ghost".to_owned()),
        700,
    ));
    assert_eq!(pending.lock().expect("登记表锁应可用").len(), 1);
    assert!(!deliver_oversized_failure(&pending, 42, None, 700));

    let (pending, mut receivers) = make_pending(&[("dropped", None)]);
    drop(receivers.remove("dropped"));
    assert!(deliver_oversized_failure(
        &pending,
        42,
        Some("dropped".to_owned()),
        5,
    ));
}

#[test]
fn register_submission_enforces_lane_and_duplicate_rules() {
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let broken = AtomicBool::new(false);
    let (outgoing, out_receiver) = mpsc::sync_channel::<(Value, tracing::Span)>(32);
    let register = |request: Value| register_submission(&pending, &broken, &outgoing, 7, request);
    let _first = register(json!({"id":"doc-1","command":"extract"})).expect("首个文档请求应登记");
    let queued = out_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("登记后请求应进入 FIFO");
    assert_eq!(queued.0["id"], "doc-1");

    let busy = register(json!({"id":"media-1","command":"transcribe"}))
        .expect_err("文档 lane 占用时媒体不得并行登记");
    assert!(busy.contains("上一个请求尚未确认结束"), "{busy}");
    let _snapshot =
        register(json!({"id":"snap-1","command":"ocr_snapshot"})).expect("截图 lane 独立");
    let duplicate =
        register(json!({"id":"doc-1","command":"extract"})).expect_err("重复 ID 不得登记");
    assert!(duplicate.contains("ID 重复"), "{duplicate}");
    let _cancel = register(json!({"id":"cancel-1","command":"cancel","target_id":"doc-1"}))
        .expect("取消应登记");
    assert!(
        pending
            .lock()
            .expect("登记表锁应可用")
            .get("doc-1")
            .expect("原请求应仍登记")
            .cancel_requested
    );
    assert!(register(json!({"command":"extract"})).is_err());
    assert!(register(json!({"id":9,"command":"extract"})).is_err());
}

#[test]
fn register_submission_rejects_broken_full_poisoned_and_closed_outgoing() {
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let (outgoing, _out_receiver) = mpsc::sync_channel::<(Value, tracing::Span)>(32);
    let broken = AtomicBool::new(true);
    let error = register_submission(
        &pending,
        &broken,
        &outgoing,
        7,
        json!({"id":"x","command":"keepalive"}),
    )
    .expect_err("断裂引擎拒绝新登记");
    assert!(error.contains("通信已中断"), "{error}");
    assert!(pending.lock().expect("登记表锁应可用").is_empty());

    let (pending, _receivers) = make_pending(&[]);
    let keepers: Vec<String> = (0..64).map(|index| format!("fill-{index}")).collect();
    let mut _filler_receivers = Vec::new();
    {
        let mut entries = pending.lock().expect("登记表锁应可用");
        for id in &keepers {
            let (sender, receiver) = mpsc::channel();
            _filler_receivers.push(receiver);
            entries.insert(
                id.clone(),
                PendingRequest {
                    sender: Some(sender),
                    lane: None,
                    span: tracing::Span::current(),
                    started: Instant::now(),
                    command: "keepalive",
                    cancel_requested: false,
                },
            );
        }
    }
    let healthy = AtomicBool::new(false);
    let error = register_submission(
        &pending,
        &healthy,
        &outgoing,
        7,
        json!({"id":"overflow","command":"keepalive"}),
    )
    .expect_err("登记表满时拒绝");
    assert!(error.contains("队列已满"), "{error}");

    let (closed_pending, _receivers) = make_pending(&[]);
    let (closed_outgoing, closed_receiver) = mpsc::sync_channel::<(Value, tracing::Span)>(1);
    drop(closed_receiver);
    let error = register_submission(
        &closed_pending,
        &healthy,
        &closed_outgoing,
        7,
        json!({"id":"closed","command":"keepalive"}),
    )
    .expect_err("FIFO 关闭时拒绝");
    assert!(error.contains("队列不可用"), "{error}");
    assert!(
        closed_pending.lock().expect("登记表锁应可用").is_empty(),
        "排队失败应撤销登记"
    );

    let (poisoned, _receivers) = make_pending(&[]);
    poison_pending(&poisoned);
    let error = register_submission(
        &poisoned,
        &healthy,
        &outgoing,
        7,
        json!({"id":"poisoned","command":"keepalive"}),
    )
    .expect_err("锁污染时拒绝");
    assert!(error.contains("请求表异常"), "{error}");
}

#[test]
fn engine_writer_thread_streams_requests_in_order() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let (pending, _receivers) = make_pending(&[]);
    let broken = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::channel::<(Value, tracing::Span)>();
    let handle = spawn_engine_writer_thread(
        SharedSink(Arc::clone(&sink)),
        receiver,
        pending,
        Arc::clone(&broken),
        7,
    );
    sender
        .send((
            json!({"id":"w1","command":"keepalive"}),
            tracing::Span::current(),
        ))
        .expect("请求应入队");
    sender
        .send((
            json!({"id":"w2","command":"extract"}),
            tracing::Span::current(),
        ))
        .expect("请求应入队");
    drop(sender);
    handle.join().expect("写线程应正常结束");
    let bytes = sink.lock().expect("汇聚锁应可用").clone();
    let lines: Vec<Value> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("每行应为完整 JSON"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["id"], "w1");
    assert_eq!(lines[1]["id"], "w2");
    assert!(!broken.load(Ordering::Acquire));
}

#[test]
fn engine_writer_failure_fails_pending_once() {
    let (pending, mut receivers) = make_pending(&[("w1", Some("document"))]);
    let broken = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::channel::<(Value, tracing::Span)>();
    let handle = spawn_engine_writer_thread(
        FailingWriter,
        receiver,
        Arc::clone(&pending),
        Arc::clone(&broken),
        7,
    );
    sender
        .send((
            json!({"id":"w1","command":"extract"}),
            tracing::Span::current(),
        ))
        .expect("请求应入队");
    drop(sender);
    handle.join().expect("写失败后线程应结束");
    let terminal = receivers
        .remove("w1")
        .expect("接收端应保留")
        .recv_timeout(Duration::from_secs(2))
        .expect("在途请求应收到失败终态");
    assert_eq!(terminal["error_kind"], "process_exited");
    assert!(broken.load(Ordering::Acquire));
}

fn run_reader(
    bytes: &[u8],
    stopping: bool,
    entries: &[(&str, Option<&'static str>)],
) -> (HashMap<String, mpsc::Receiver<Value>>, Arc<AtomicBool>) {
    let (pending, receivers) = make_pending(entries);
    let broken = Arc::new(AtomicBool::new(false));
    let handle = spawn_engine_reader_thread(
        Cursor::new(bytes.to_vec()),
        pending,
        Arc::clone(&broken),
        Arc::new(AtomicBool::new(stopping)),
        4242,
    );
    handle.join().expect("读线程应正常结束");
    (receivers, broken)
}

#[test]
fn engine_reader_delivers_pruned_responses_until_eof() {
    let bytes = "{\"id\":\"r1\",\"ok\":true,\"document\":{\"content\":\"正文\",\"pages\":[1],\"images\":[{\"path\":\"a.png\"}]}}\n{\"id\":\"r2\",\"ok\":true,\"markdown\":\"done\"}\n";
    let (mut receivers, broken) = run_reader(
        bytes.as_bytes(),
        false,
        &[("r1", Some("document")), ("r2", Some("document"))],
    );
    let first = receivers
        .remove("r1")
        .expect("接收端应保留")
        .recv_timeout(Duration::from_secs(2))
        .expect("首个响应应交付");
    assert_eq!(first["document"]["content"], "正文");
    assert!(first["document"].get("pages").is_none());
    assert!(first["document"].get("images").is_some());
    let second = receivers
        .remove("r2")
        .expect("接收端应保留")
        .recv_timeout(Duration::from_secs(2))
        .expect("第二个响应应交付");
    assert_eq!(second["markdown"], "done");
    assert!(broken.load(Ordering::Acquire), "EOF 后通信视为断裂");
}

#[test]
fn engine_reader_unknown_id_and_bad_lines_fail_all_pending() {
    let (mut receivers, broken) = run_reader(
        b"{\"id\":\"ghost\",\"ok\":true}\n",
        false,
        &[("waiting", Some("snapshot"))],
    );
    let terminal = receivers
        .remove("waiting")
        .expect("接收端应保留")
        .recv_timeout(Duration::from_secs(2))
        .expect("未知 ID 后在途请求应立即失败");
    assert_eq!(terminal["error_kind"], "process_exited");
    assert!(broken.load(Ordering::Acquire));

    let (mut receivers, _) = run_reader(
        b"{\"ok\":true,\"markdown\":\"no id\"}\n",
        false,
        &[("waiting", None)],
    );
    assert_eq!(
        receivers
            .remove("waiting")
            .expect("接收端应保留")
            .recv_timeout(Duration::from_secs(2))
            .expect("缺 ID 后在途请求应失败")["error_kind"],
        "process_exited"
    );

    let (mut receivers, _) = run_reader(b"{oops}\n", false, &[("waiting", None)]);
    assert_eq!(
        receivers
            .remove("waiting")
            .expect("接收端应保留")
            .recv_timeout(Duration::from_secs(2))
            .expect("坏行后在途请求应失败")["error_kind"],
        "process_exited"
    );
}

#[test]
fn engine_reader_closed_while_stopping_and_dropped_receiver() {
    let (mut receivers, _) = run_reader(b"", true, &[("pending-stop", None)]);
    assert_eq!(
        receivers
            .remove("pending-stop")
            .expect("接收端应保留")
            .recv_timeout(Duration::from_secs(2))
            .expect("停止关闭后仍应交付终态")["error_kind"],
        "process_exited"
    );

    let (pending, mut receivers) = make_pending(&[("gone", None)]);
    drop(receivers.remove("gone"));
    let broken = Arc::new(AtomicBool::new(false));
    let handle = spawn_engine_reader_thread(
        Cursor::new(b"{\"id\":\"gone\",\"ok\":true}\n".to_vec()),
        Arc::clone(&pending),
        broken,
        Arc::new(AtomicBool::new(false)),
        4242,
    );
    handle.join().expect("接收端离开后读线程应继续到 EOF");
    assert!(pending.lock().expect("登记表锁应可用").is_empty());
}

#[test]
fn activate_runtime_reports_missing_assets_without_creating_engine() {
    let root = tempfile::tempdir().expect("创建隔离运行目录");
    let mut slot: Option<Engine> = None;
    let error = activate_runtime(&mut slot, root.path(), false).expect_err("资产缺失应拒绝迁移");
    assert!(error.contains("缺失"), "{error}");
    assert!(slot.is_none());
}

// ---------------------------------------------------------------------------
// client：登记确认、终态恢复、取消辅助、预检与连接核心
// ---------------------------------------------------------------------------

struct SubmissionProbe<'a> {
    cursor: Cursor<Vec<u8>>,
    submitted: &'a AtomicBool,
    acknowledgement_bytes: usize,
}

impl Read for SubmissionProbe<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.cursor.read(bytes)
    }
}

impl BufRead for SubmissionProbe<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        assert_eq!(
            self.submitted.load(Ordering::Acquire),
            self.cursor.position() >= self.acknowledgement_bytes as u64,
        );
        self.cursor.fill_buf()
    }

    fn consume(&mut self, bytes: usize) {
        self.cursor.consume(bytes);
    }
}

#[test]
fn submission_acknowledgement_carries_only_routing_fields() {
    let ack = submission_acknowledgement(&json!({"id":"req-9"}), 4242);
    assert_eq!(ack["id"], "req-9");
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["jchtools_request_submitted"], true);
    assert_eq!(ack["jchtools_xberg_pid"], 4242);
    assert_eq!(ack["jchtools_broker_pid"], std::process::id());
    assert_eq!(ack["jchtools_broker_protocol"], BROKER_PROTOCOL);
    assert_eq!(submission_acknowledgement(&json!({}), 1)["id"], Value::Null);
}

#[test]
fn cancellation_waits_for_original_submission_before_terminal() {
    let submitted = AtomicBool::new(false);
    let acknowledgement = submission_acknowledgement(&json!({"id":"original"}), 7);
    let terminal = json!({"id":"original","ok":false,"error_kind":"cancelled","jchtools_broker_protocol":BROKER_PROTOCOL});
    let bytes = format!("{acknowledgement}\n{terminal}\n");
    let mut reader = SubmissionProbe {
        cursor: Cursor::new(bytes.into_bytes()),
        submitted: &submitted,
        acknowledgement_bytes: acknowledgement.to_string().len() + 1,
    };
    let received =
        read_broker_terminal(&mut reader, &json!("original"), Some(&submitted), None).unwrap();
    assert!(submitted.load(Ordering::Acquire));
    assert_eq!(received, terminal);
}

#[test]
fn failed_or_unowned_submission_never_enables_cancellation() {
    for kind in ["shared_runtime", "process_exited"] {
        let submitted = AtomicBool::new(false);
        let terminal = json!({"id":"original","ok":false,"error_kind":kind,"jchtools_broker_protocol":BROKER_PROTOCOL});
        let received = read_broker_terminal(
            &mut Cursor::new(format!("{terminal}\n").into_bytes()),
            &json!("original"),
            Some(&submitted),
            None,
        )
        .unwrap();
        assert_eq!(received, terminal);
        assert!(!submitted.load(Ordering::Acquire));
    }
    let submitted = AtomicBool::new(false);
    let unrelated = submission_acknowledgement(&json!({"id":"snapshot"}), 7);
    assert!(read_broker_terminal(
        &mut Cursor::new(format!("{unrelated}\n").into_bytes()),
        &json!("original"),
        Some(&submitted),
        None,
    )
    .is_err());
    assert!(!submitted.load(Ordering::Acquire));

    let mut rejected_ack = submission_acknowledgement(&json!({"id":"original"}), 7);
    rejected_ack["ok"] = json!(false);
    assert!(read_broker_terminal(
        &mut Cursor::new(format!("{rejected_ack}\n").into_bytes()),
        &json!("original"),
        Some(&submitted),
        None,
    )
    .is_err());
    assert!(!submitted.load(Ordering::Acquire));
}

#[test]
fn submission_confirmation_requires_one_matching_terminal() {
    let acknowledgement = submission_acknowledgement(&json!({"id":"original"}), 7);
    for next in [
        acknowledgement.clone(),
        json!({"id":"snapshot","ok":true,"jchtools_broker_protocol":BROKER_PROTOCOL}),
    ] {
        let submitted = AtomicBool::new(false);
        let bytes = format!("{acknowledgement}\n{next}\n");
        assert!(read_broker_terminal(
            &mut Cursor::new(bytes.into_bytes()),
            &json!("original"),
            Some(&submitted),
            None,
        )
        .is_err());
        assert!(submitted.load(Ordering::Acquire));
    }
    let submitted = AtomicBool::new(false);
    let old = json!({"id":"original","ok":true,"jchtools_broker_protocol":2});
    assert!(read_broker_terminal(
        &mut Cursor::new(format!("{old}\n").into_bytes()),
        &json!("original"),
        Some(&submitted),
        None,
    )
    .is_err());
    assert!(!submitted.load(Ordering::Acquire));
}

#[test]
fn acknowledged_request_preserves_completion_and_engine_failure() {
    let acknowledgement = submission_acknowledgement(&json!({"id":"original"}), 7);
    for terminal in [
        json!({"id":"original","ok":true,"markdown":"已完成","jchtools_broker_protocol":BROKER_PROTOCOL}),
        json!({"id":"original","ok":false,"error_kind":"process_exited","jchtools_broker_protocol":BROKER_PROTOCOL}),
    ] {
        let submitted = AtomicBool::new(false);
        let bytes = format!("{acknowledgement}\n{terminal}\n");
        let received = read_broker_terminal(
            &mut Cursor::new(bytes.into_bytes()),
            &json!("original"),
            Some(&submitted),
            None,
        )
        .unwrap();
        assert!(submitted.load(Ordering::Acquire));
        assert_eq!(received, terminal);
    }
    let submitted = AtomicBool::new(false);
    assert!(read_broker_terminal(
        &mut Cursor::new(format!("{acknowledgement}\n").into_bytes()),
        &json!("original"),
        Some(&submitted),
        None,
    )
    .is_err());
    assert!(submitted.load(Ordering::Acquire));
}

#[test]
fn acknowledgement_drops_terminal_deadline_guard() {
    let submitted = AtomicBool::new(false);
    let acknowledgement = submission_acknowledgement(&json!({"id":"original"}), 7);
    let terminal = json!({"id":"original","ok":true,"jchtools_broker_protocol":BROKER_PROTOCOL});
    let bytes = format!("{acknowledgement}\n{terminal}\n");
    let mut deadline = Some(IoDeadline::new(Duration::from_secs(60)).expect("看门狗可创建"));
    let received = read_broker_terminal(
        &mut Cursor::new(bytes.into_bytes()),
        &json!("original"),
        Some(&submitted),
        Some(&mut deadline),
    )
    .expect("确认后终态应交付");
    assert_eq!(received, terminal);
    assert!(deadline.is_none(), "确认后同步读看门狗必须先撤销");
}

#[test]
fn query_and_control_exchanges_do_not_require_submission_acknowledgement() {
    for id in [
        "cancel",
        "broker-state",
        "broker-stop",
        "broker-update-state",
        "broker-update-stop",
        "broker-force-stop",
        "keepalive",
        "capabilities",
    ] {
        let terminal = json!({"id":id,"ok":true,"accepted":false,"commands":["cancel"],"jchtools_broker_protocol":BROKER_PROTOCOL});
        let received = read_broker_terminal(
            &mut Cursor::new(format!("{terminal}\n").into_bytes()),
            &json!(id),
            None,
            None,
        )
        .unwrap();
        assert_eq!(received, terminal);
    }
    let acknowledgement = submission_acknowledgement(&json!({"id":"query"}), 7);
    assert!(read_broker_terminal(
        &mut Cursor::new(format!("{acknowledgement}\n").into_bytes()),
        &json!("query"),
        None,
        None,
    )
    .is_err());
}

#[test]
fn timeout_cancel_terminal_retains_actual_reason() {
    for spelling in ["cancelled", "canceled"] {
        let cancelled = json!({"id":"request-1","ok":false,"error_kind":spelling,"error":spelling});
        let timed_out = restore_timeout_kind(cancelled.clone(), true);
        assert_eq!(timed_out["id"], "request-1");
        assert_eq!(timed_out["error_kind"], "timeout");
        assert_eq!(timed_out["error"], "Xberg 请求已超时");
        assert_eq!(restore_timeout_kind(cancelled.clone(), false), cancelled);
    }
    let exited = json!({"ok":false,"error_kind":"process_exited","error":"通信中断"});
    assert_eq!(restore_timeout_kind(exited.clone(), true), exited);
}

#[test]
fn cancellation_deadline_reason_covers_all_six_states() {
    let cases = [
        (true, true, false, "超时且取消接口未在 1 秒内确认"),
        (false, true, false, "已请求取消但接口未在 1 秒内确认"),
        (true, false, true, "超时且取消接口失败"),
        (false, false, true, "取消接口失败"),
        (true, false, false, "超时且取消接口已返回"),
        (false, false, false, "已请求取消且接口已返回"),
    ];
    let mut seen = Vec::new();
    for (timed_out, pending, failed, fragment) in cases {
        let reason = cancellation_deadline_reason(timed_out, pending, failed);
        assert!(reason.contains(fragment), "{reason}");
        seen.push(reason);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), cases.len(), "六种状态文案必须互不相同");
}

#[test]
fn poll_cancellation_harvests_only_ready_results() {
    let mut none: Option<mpsc::Receiver<Result<(), String>>> = None;
    assert_eq!(poll_cancellation(&mut none), (false, None));

    let (sender, receiver) = mpsc::channel();
    let mut pending = Some(receiver);
    assert_eq!(poll_cancellation(&mut pending), (false, None));
    assert!(pending.is_some(), "未就绪结果必须保留");
    sender.send(Ok(())).expect("发送取消结果");
    assert_eq!(poll_cancellation(&mut pending), (true, None));
    assert!(pending.is_none());

    let (sender, receiver) = mpsc::channel();
    let mut pending = Some(receiver);
    sender
        .send(Err("cancel refused".to_owned()))
        .expect("发送取消结果");
    assert_eq!(
        poll_cancellation(&mut pending),
        (true, Some("cancel refused".to_owned()))
    );

    let (sender, receiver) = mpsc::channel();
    let mut pending = Some(receiver);
    drop(sender);
    assert_eq!(
        poll_cancellation(&mut pending),
        (true, Some("取消接口线程退出".to_owned()))
    );
}

#[test]
fn preflight_rejects_bad_budgets_and_missing_root() {
    let root = tempfile::tempdir().expect("创建隔离根目录");
    let (deadline, canonical) =
        preflight_deadline_and_root(root.path(), Duration::from_secs(30)).expect("合法预检应通过");
    assert_eq!(
        canonical,
        std::fs::canonicalize(root.path()).expect("夹具根可规范化")
    );
    assert!(deadline > Instant::now());
    let zero = preflight_deadline_and_root(root.path(), Duration::ZERO).expect_err("零期限应拒绝");
    assert!(zero.contains("期限已到"), "{zero}");
    let huge = preflight_deadline_and_root(root.path(), Duration::MAX).expect_err("溢定期限应拒绝");
    assert!(huge.contains("期限过大"), "{huge}");
    let missing =
        preflight_deadline_and_root(&root.path().join("does-not-exist"), Duration::from_secs(1))
            .expect_err("缺失根目录应拒绝");
    assert!(missing.contains("目录不可读"), "{missing}");
}

#[test]
fn duration_max_is_rejected_before_broker_start() {
    let error = request_via_broker(
        Path::new("C:\\this-path-is-not-read"),
        &json!({"id":"duration-max","command":"keepalive"}),
        Duration::MAX,
        &AtomicBool::new(false),
        "duration-max",
    )
    .expect_err("Duration::MAX 必须在启动代理前明确拒绝");
    assert!(error.contains("未启动共享代理"), "{error}");
    let zero = request_via_broker(
        Path::new("C:\\this-path-is-not-read"),
        &json!({"id":"zero","command":"keepalive"}),
        Duration::ZERO,
        &AtomicBool::new(false),
        "zero",
    )
    .expect_err("零期限必须在启动代理前拒绝");
    assert!(zero.contains("期限已到"), "{zero}");
}

#[test]
fn connect_pipe_uses_injected_open_verify_and_start_gate() {
    let named = tempfile::NamedTempFile::new().expect("创建常规文件充当连接端点");
    let path = named.path().to_string_lossy().into_owned();
    let allow = || Ok::<(), String>(());
    let (result, attempt, _) = connect_pipe(
        &path,
        false,
        Instant::now() + Duration::from_secs(2),
        &|pipe: std::fs::File| Ok(pipe),
        &allow,
    );
    assert!(result.is_ok());
    assert_eq!(attempt, 1);

    let past = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("过去时刻可构造");
    let (result, attempt, _) =
        connect_pipe(&path, false, past, &|pipe: std::fs::File| Ok(pipe), &allow);
    assert_eq!(attempt, 0);
    assert!(result.expect_err("过期期限应拒绝").contains("连接期限已到"));

    let (result, _, _) = connect_pipe(
        &path,
        false,
        Instant::now() + Duration::from_secs(2),
        &|_pipe: std::fs::File| Err("peer-mismatch".to_owned()),
        &allow,
    );
    assert_eq!(result.expect_err("对端校验失败应透传"), "peer-mismatch");
}

#[test]
fn connect_pipe_polls_until_deadline_and_respects_start_gate() {
    let root = tempfile::tempdir().expect("创建隔离目录");
    let missing = root
        .path()
        .join("no-such-pipe")
        .to_string_lossy()
        .into_owned();
    let allow = || Ok::<(), String>(());
    let (result, attempt, _) = connect_pipe(
        &missing,
        false,
        Instant::now() + Duration::from_millis(80),
        &|pipe: std::fs::File| Ok(pipe),
        &allow,
    );
    assert!(attempt >= 2);
    assert!(result.expect_err("无代理时应超时").contains("连接超时"));

    let (result, _, _) = connect_pipe(
        &missing,
        true,
        Instant::now() + Duration::from_secs(5),
        &|pipe: std::fs::File| Ok(pipe),
        &|| Err("blocked-marker".to_owned()),
    );
    assert_eq!(result.expect_err("启动闸门应拒绝"), "blocked-marker");

    let (result, _, _) = connect_pipe(
        &missing,
        true,
        Instant::now() + Duration::from_millis(80),
        &|pipe: std::fs::File| Ok(pipe),
        &allow,
    );
    assert!(result
        .expect_err("允许启动也受原期限约束")
        .contains("连接超时"));
}

#[test]
fn verify_peer_rejects_a_regular_file_handle() {
    let file = tempfile::tempfile().expect("创建常规文件句柄");
    let error = verify_peer(file).expect_err("非命名管道不得被当作本安装代理");
    assert!(error.contains("不能复用其他安装"), "{error}");
}

#[test]
fn client_request_zero_budget_fails_before_transport() {
    let error = request(
        Path::new("C:\\this-path-is-not-read"),
        &json!({"id":"client-zero","command":"extract","document":"private-sentinel"}),
        Duration::ZERO,
        &AtomicBool::new(false),
        "client-zero-operation",
    )
    .expect_err("零预算应立即失败");
    assert!(error.contains("期限已到"), "{error}");
    assert!(!error.contains("private-sentinel"));
}

// ---------------------------------------------------------------------------
// background：身份、停止标记与无代理时的控制核心
// ---------------------------------------------------------------------------

#[test]
fn identity_and_marker_naming_are_root_bound() {
    let first_root = Path::new("synthetic-state-a");
    let second_root = Path::new("synthetic-state-b");
    let first = identity_for(first_root).expect("当前会话身份可查询");
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(identity_for(first_root).expect("同根身份稳定"), first);
    assert_ne!(identity_for(second_root).expect("异根身份可查询"), first);
    assert_eq!(pipe_for("abc"), r"\\.\pipe\jchtools-xberg-abc");
    assert_eq!(
        marker_for(first_root, "id9"),
        first_root.join("background-stopped-id9")
    );
}

#[test]
fn stopped_marker_lifecycle_is_contained_in_one_root() {
    let root = tempfile::tempdir().expect("创建隔离状态目录");
    let marker = root.path().join("nested").join("background-stopped-test");
    allowed_at(&marker).expect("无标记时允许启动");
    resume_at(&marker).expect("无标记时恢复也应成功");
    write_stopped_marker(&marker).expect("应创建父目录并写入标记");
    assert_eq!(std::fs::read(&marker).expect("标记应存在"), b"stopped");
    assert!(allowed_at(&marker)
        .expect_err("有标记时禁止自动启动")
        .contains("后台已从托盘退出"));
    resume_at(&marker).expect("应删除标记");
    assert!(!marker.exists());
    allowed_at(&marker).expect("删除标记后允许启动");

    let blocker = root.path().join("blocker-file");
    std::fs::write(&blocker, b"x").expect("创建障碍文件");
    assert!(write_stopped_marker(&blocker.join("marker")).is_err());

    let marker_directory = root.path().join("marker-as-directory");
    std::fs::create_dir(&marker_directory).expect("创建目录状标记");
    assert!(write_stopped_marker(&marker_directory).is_err());

    let directory_marker = root.path().join("resume-directory");
    std::fs::create_dir(&directory_marker).expect("创建目录");
    assert!(
        resume_at(&directory_marker).is_err(),
        "目录不可作为标记删除"
    );
}

#[test]
fn background_stop_marker_requires_accepted_stop_response() {
    let rejected = json!({"ok": false, "error": "文档任务仍在运行"});
    assert!(!should_mark_background_stopped(
        "broker-force-stop",
        &rejected
    ));
    assert!(should_mark_background_stopped(
        "broker-stop",
        &json!({"ok":true,"running":true,"stopping":true})
    ));
    assert!(should_mark_background_stopped(
        "broker-force-stop",
        &json!({"ok":true,"running":false})
    ));
    assert!(!should_mark_background_stopped(
        "broker-stop",
        &json!({"ok":true,"running":true,"stopping":false})
    ));
    assert!(!should_mark_background_stopped(
        "broker-state",
        &json!({"ok":true,"running":false,"stopping":true})
    ));
    assert!(!should_mark_background_stopped(
        "broker-stop",
        &json!({"running":false,"stopping":true})
    ));
}

#[test]
fn peer_image_accepted_only_for_bundled_hosts_in_install_dir() {
    let install = Path::new(r"C:\install");
    assert!(peer_image_accepted(
        Path::new(r"C:\install\JchTools.exe"),
        install
    ));
    assert!(peer_image_accepted(
        Path::new(r"C:\install\JchTools.Background.exe"),
        install
    ));
    assert!(!peer_image_accepted(
        Path::new(r"C:\elsewhere\JchTools.Background.exe"),
        install
    ));
    assert!(!peer_image_accepted(
        Path::new(r"C:\install\snap-ocr-worker.exe"),
        install
    ));
    assert!(!peer_image_accepted(
        Path::new(r"C:\install\other.exe"),
        install
    ));
    assert!(!peer_image_accepted(
        Path::new(r"C:\elsewhere\JchTools.exe"),
        install
    ));
    assert!(!peer_image_accepted(Path::new(r"C:\install"), install));
    assert!(!peer_image_accepted(Path::new("JchTools.exe"), install));
}

fn background_opener_not_found() -> impl Fn(&str) -> std::io::Result<std::fs::File> {
    |_name: &str| {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "synthetic missing pipe",
        ))
    }
}

#[test]
fn background_command_without_broker_reports_not_running() {
    let root = tempfile::tempdir().expect("创建隔离状态目录");
    let state = background_command_at(
        "broker-state",
        false,
        root.path(),
        "test-id",
        &background_opener_not_found(),
    )
    .expect("无代理查询应成功");
    assert_eq!(state["ok"], true);
    assert_eq!(state["running"], false);
    assert!(
        !marker_for(root.path(), "test-id").exists(),
        "查询不得写停止标记"
    );

    let stop = background_command_at(
        "broker-stop",
        false,
        root.path(),
        "test-id",
        &background_opener_not_found(),
    )
    .expect("无代理停止应成功");
    assert_eq!(stop["running"], false);
    assert!(marker_for(root.path(), "test-id").exists());

    let permission = background_command_at(
        "broker-state",
        false,
        root.path(),
        "test-id",
        &|_name: &str| -> std::io::Result<std::fs::File> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "synthetic denied",
            ))
        },
    )
    .expect_err("非缺失错误不得误报已退出");
    assert!(permission.contains("后台控制连接失败"), "{permission}");
}

#[test]
fn background_command_tray_requires_idle_start_lock() {
    let root = tempfile::tempdir().expect("创建隔离状态目录");
    let lock_path = root.path().join("xberg-test-id.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("创建启动锁夹具");
    fs2::FileExt::try_lock_exclusive(&lock_file).expect("夹具应独占启动锁");
    let error = background_command_at(
        "broker-state",
        true,
        root.path(),
        "test-id",
        &background_opener_not_found(),
    )
    .expect_err("启动锁被占时不得误报已退出");
    assert!(error.contains("正在启动或收尾"), "{error}");
    drop(lock_file);

    let state = background_command_at(
        "broker-state",
        true,
        root.path(),
        "test-id",
        &background_opener_not_found(),
    )
    .expect("锁空闲时托盘查询应成功");
    assert_eq!(state["running"], false);
    assert!(!marker_for(root.path(), "test-id").exists());
}

#[test]
fn background_command_regular_file_never_becomes_a_broker() {
    let root = tempfile::tempdir().expect("创建隔离状态目录");
    let error = background_command_at(
        "broker-state",
        false,
        root.path(),
        "test-id",
        &|_name: &str| tempfile::tempfile(),
    )
    .expect_err("常规文件没有代理协议终态");
    assert!(error.contains("中断或缺少换行"), "{error}");

    let tray_error = background_command_at(
        "broker-stop",
        true,
        root.path(),
        "test-id",
        &|_name: &str| tempfile::tempfile(),
    )
    .expect_err("托盘路径必须先核验本安装对端");
    assert!(tray_error.contains("本安装"), "{tray_error}");
    assert!(!marker_for(root.path(), "test-id").exists());
}

#[test]
fn update_control_without_broker_does_not_disable_later_launches() {
    let root = tempfile::tempdir().expect("创建隔离状态目录");
    let no_peer = &|_pid: u32, _wait: bool| None;
    background_control_for_update_at(
        false,
        root.path(),
        "test-id",
        &background_opener_not_found(),
        no_peer,
    )
    .expect("无代理维护查询应成功");
    assert!(!marker_for(root.path(), "test-id").exists());
    background_control_for_update_at(
        true,
        root.path(),
        "test-id",
        &background_opener_not_found(),
        no_peer,
    )
    .expect("无代理维护停止应成功");
    assert!(!marker_for(root.path(), "test-id").exists());

    let denied = background_control_for_update_at(
        false,
        root.path(),
        "test-id",
        &|_name: &str| -> std::io::Result<std::fs::File> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "synthetic denied",
            ))
        },
        no_peer,
    )
    .expect_err("无法打开管道不得误报空闲");
    assert!(denied.contains("无法确认共享后台是否空闲"), "{denied}");

    let unverified = background_control_for_update_at(
        true,
        root.path(),
        "test-id",
        &|_name: &str| tempfile::tempfile(),
        no_peer,
    )
    .expect_err("无法核验对端时不得停止");
    assert!(unverified.contains("属于本安装"), "{unverified}");

    let lock = OpenOptions::new().create_new(true).read(true).write(true)
        .open(root.path().join("xberg-test-id.lock")).expect("隔离启动锁");
    fs2::FileExt::try_lock_exclusive(&lock).expect("夹具保持原进程启动权");
    let unconfirmed = background_control_for_update_at(
        true, root.path(), "test-id", &background_opener_not_found(), no_peer,
    ).expect_err("没有管道不代表持锁代理已退");
    assert!(unconfirmed.contains("正在启动或收尾"));
}

// ---------------------------------------------------------------------------
// server：托管状态、控制响应与完整 handle（常规文件承载双向行协议）
// ---------------------------------------------------------------------------

#[test]
fn hosted_state_is_absent_until_a_host_registers() {
    assert_eq!(hosted_ownership(), None);
    assert_eq!(hosted_engine_active(), None, "没有宿主时不能报告引擎空闲");
    let error = wait_for_hosted_stop(Duration::from_millis(1)).expect_err("未登记宿主时等待应失败");
    assert!(error.contains("没有登记"), "{error}");
    assert!(!retire_idle_host_if(|| panic!("尚未登记宿主，不能提交退休")));
}

#[test]
fn active_handler_counts_between_new_and_drop() {
    let handlers = Arc::new(AtomicUsize::new(0));
    {
        let _handler = ActiveHandler::new(&handlers);
        assert_eq!(handlers.load(Ordering::Acquire), 1);
    }
    assert_eq!(handlers.load(Ordering::Acquire), 0);
}

fn read_file_text(file: &mut std::fs::File) -> String {
    file.seek(SeekFrom::Start(0)).expect("定位文件头");
    let mut text = String::new();
    file.read_to_string(&mut text).expect("读取文件内容");
    text
}

#[test]
fn write_pipe_response_writes_one_json_line() {
    let mut pipe = tempfile::tempfile().expect("创建常规文件句柄");
    let response = json!({"id":"p1","ok":true,"value":3});
    write_pipe_response(&mut pipe, &response, Some(42), Instant::now())
        .expect("常规文件写回应成功");
    let text = read_file_text(&mut pipe);
    assert_eq!(
        serde_json::from_str::<Value>(text.trim()).expect("应为完整 JSON"),
        response
    );

    let named = tempfile::NamedTempFile::new().expect("创建只读夹具");
    let mut readonly = OpenOptions::new()
        .read(true)
        .open(named.path())
        .expect("以只读打开夹具");
    let error = write_pipe_response(&mut readonly, &response, None, Instant::now())
        .expect_err("只读句柄写回应失败");
    assert!(error.contains("写入失败"), "{error}");
}

fn run_control(request: Value, command: &'static str) -> (Value, Arc<AtomicBool>) {
    let mut pipe = tempfile::tempfile().expect("创建常规文件句柄");
    let engine: Mutex<Option<Engine>> = Mutex::new(None);
    let stopping = Arc::new(AtomicBool::new(false));
    let handlers = AtomicUsize::new(0);
    match handle_control_request(
        &engine,
        &stopping,
        &request,
        &mut pipe,
        command,
        (Some(7), Instant::now()),
        &handlers,
    ) {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("stage {}: {}", error.stage, error.error),
        None => panic!("控制命令应被处理"),
    }
    let text = read_file_text(&mut pipe);
    let response: Value = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .last()
        .expect("应写回一行响应");
    (response, stopping)
}

#[test]
fn control_requests_ignore_non_control_commands() {
    let mut pipe = tempfile::tempfile().expect("创建常规文件句柄");
    let engine: Mutex<Option<Engine>> = Mutex::new(None);
    let stopping = AtomicBool::new(false);
    let handlers = AtomicUsize::new(0);
    for request in [
        json!({"id":"x1"}),
        json!({"id":"x2","command":"extract"}),
        json!({"id":"x3","command":3}),
    ] {
        assert!(handle_control_request(
            &engine,
            &stopping,
            &request,
            &mut pipe,
            "extract",
            (None, Instant::now()),
            &handlers,
        )
        .is_none());
    }
}

#[test]
fn control_state_stop_and_force_stop_on_empty_engine() {
    let (state, stopping) =
        run_control(json!({"id":"s1","command":"broker-state"}), "broker_state");
    assert_eq!(state["id"], "s1");
    assert_eq!(state["ok"], true);
    assert_eq!(state["running"], true);
    assert_eq!(state["active"], 0);
    assert_eq!(state["stopping"], false);
    assert_eq!(state["jchtools_broker_protocol"], BROKER_PROTOCOL);
    assert!(!stopping.load(Ordering::Acquire));

    let (state, _) = run_control(
        json!({"id":"s2","command":"broker-state","target_id":"task-1"}),
        "broker_state",
    );
    assert_eq!(state["original_pending"], false);

    let (stopped, stopping) =
        run_control(json!({"id":"s3","command":"broker-stop"}), "broker_stop");
    assert_eq!(stopped["stopping"], true);
    assert!(stopping.load(Ordering::Acquire));

    let (forced, stopping) = run_control(
        json!({"id":"s4","command":"broker-force-stop"}),
        "broker_force_stop",
    );
    assert_eq!(forced["ok"], true);
    assert_eq!(forced["stopping"], true);
    assert!(stopping.load(Ordering::Acquire));
}

#[test]
fn maintenance_control_rejects_unverified_pipe_peer() {
    for command in ["broker-update-state", "broker-update-stop"] {
        let (response, stopping) = run_control(
            json!({"id":"m1","command":command}),
            if command == "broker-update-stop" {
                "broker_update_stop"
            } else {
                "broker_update_state"
            },
        );
        assert_eq!(response["ok"], false, "{command}");
        assert!(
            response["error"]
                .as_str()
                .expect("错误文案")
                .contains("只接受本安装"),
            "{response}"
        );
        assert!(!stopping.load(Ordering::Acquire), "{command} 不得触发停止");
    }
}

struct HandleRun {
    result: Result<(), String>,
    text: String,
    handlers: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
}

fn run_handle(envelope: &Value, stopping: bool) -> HandleRun {
    let mut pipe = tempfile::tempfile().expect("创建双向行协议承载文件");
    write_json(&mut pipe, envelope).expect("写入测试信封");
    pipe.seek(SeekFrom::Start(0)).expect("定位到文件头");
    let wire = pipe.try_clone().expect("复制句柄");
    let engine: Mutex<Option<Engine>> = Mutex::new(None);
    let stopping_flag = Arc::new(AtomicBool::new(stopping));
    let handlers = Arc::new(AtomicUsize::new(0));
    let result = handle(wire, &engine, &stopping_flag, &handlers);
    let text = read_file_text(&mut pipe);
    HandleRun {
        result,
        text,
        handlers,
        stopping: stopping_flag,
    }
}

fn broker_response(text: &str) -> Value {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .rfind(|value| value.get("jchtools_broker_protocol").is_some())
        .expect("应有代理协议响应行")
}

#[test]
fn handle_answers_state_and_stop_without_engine() {
    let state = run_handle(
        &json!({"runtime_dir":"C:\\synthetic-root","request":{"id":"s1","command":"broker-state"}}),
        false,
    );
    state.result.expect("状态查询应成功写回");
    let response = broker_response(&state.text);
    assert_eq!(response["id"], "s1");
    assert_eq!(response["ok"], true);
    assert_eq!(response["running"], true);
    assert_eq!(state.handlers.load(Ordering::Acquire), 0);

    let stop = run_handle(
        &json!({"runtime_dir":"C:\\synthetic-root","request":{"id":"s2","command":"broker-stop"}}),
        false,
    );
    stop.result.expect("停止应成功写回");
    assert_eq!(broker_response(&stop.text)["stopping"], true);
    assert!(stop.stopping.load(Ordering::Acquire));
}

#[test]
fn handle_cancel_without_engine_needs_no_spawn() {
    let run = run_handle(
        &json!({"runtime_dir":"C:\\synthetic-root","request":{"id":"c1","command":"cancel","target_id":"gone"}}),
        false,
    );
    run.result.expect("无引擎取消应直接应答");
    let response = broker_response(&run.text);
    assert_eq!(response["id"], "c1");
    assert_eq!(response["ok"], true);
    assert_eq!(response["accepted"], false);
}

#[test]
fn handle_stopping_gate_missing_root_and_bad_activation_root() {
    let gated = run_handle(
        &json!({"runtime_dir":"C:\\synthetic-root","request":{"id":"e1","command":"extract","timeout_ms":1000}}),
        true,
    );
    gated.result.expect("停止期拒绝也应完整写回");
    let response = broker_response(&gated.text);
    assert_eq!(response["ok"], false);
    assert_eq!(response["error_kind"], "shared_runtime");
    assert!(
        response["error"]
            .as_str()
            .expect("错误文案")
            .contains("后台正在退出"),
        "{response}"
    );

    let missing = run_handle(&json!({"request":{"id":"e2","command":"extract"}}), false);
    assert!(missing
        .result
        .expect_err("缺目录应无响应失败")
        .contains("缺少 Xberg 目录"));

    let root = tempfile::tempdir().expect("创建隔离目录");
    let missing_root = root.path().join("no-such-root");
    let activated = run_handle(
        &json!({"runtime_dir":missing_root.to_string_lossy(),"request":{"id":"a1","command":"broker-activate-bundled"}}),
        false,
    );
    activated.result.expect("激活校验失败应完整写回");
    let response = broker_response(&activated.text);
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .expect("错误文案")
            .contains("随包 Xberg 目录不可读"),
        "{response}"
    );
}

#[test]
fn handle_rejects_malformed_empty_and_poisoned_inputs() {
    let mut pipe = tempfile::tempfile().expect("创建承载文件");
    pipe.write_all(b"{oops}\n").expect("写入坏信封");
    pipe.seek(SeekFrom::Start(0)).expect("定位文件头");
    let wire = pipe.try_clone().expect("复制句柄");
    let engine: Mutex<Option<Engine>> = Mutex::new(None);
    let error = handle(
        wire,
        &engine,
        &AtomicBool::new(false),
        &Arc::new(AtomicUsize::new(0)),
    )
    .expect_err("坏 JSON 信封应失败");
    assert!(error.contains("无效 JSON"), "{error}");

    let empty = tempfile::tempfile().expect("创建空承载文件");
    let error = handle(
        empty,
        &engine,
        &AtomicBool::new(false),
        &Arc::new(AtomicUsize::new(0)),
    )
    .expect_err("空信封应失败");
    assert!(error.contains("中断或缺少换行"), "{error}");

    let mut pipe = tempfile::tempfile().expect("创建承载文件");
    write_json(
        &mut pipe,
        &json!({"request":{"id":"s1","command":"broker-state"}}),
    )
    .expect("写入状态信封");
    pipe.seek(SeekFrom::Start(0)).expect("定位文件头");
    let wire = pipe.try_clone().expect("复制句柄");
    let poisoned: Arc<Mutex<Option<Engine>>> = Arc::new(Mutex::new(None));
    {
        let shared = Arc::clone(&poisoned);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = shared.lock().expect("上锁污染");
            panic!("synthetic poison");
        }));
    }
    let error = handle(
        wire,
        &poisoned,
        &AtomicBool::new(false),
        &Arc::new(AtomicUsize::new(0)),
    )
    .expect_err("状态锁污染应拒绝登记");
    assert!(error.contains("后台状态异常"), "{error}");
}

#[test]
fn watchdog_stopping_with_no_engine_reports_stopped() {
    let (sender, receiver) = mpsc::channel();
    let watchdog = spawn_broker_watchdog(
        Arc::new(Mutex::new(None)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicUsize::new(0)),
        Instant::now(),
        true,
        move || {
            let _ = sender.send(());
        },
    );
    receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("空引擎停止后看门狗应报告已回收");
    watchdog.join().unwrap();
}

// ---------------------------------------------------------------------------
// deadline：同步 I/O 看门狗在进程内构造与到期
// ---------------------------------------------------------------------------

#[test]
fn activate_bundled_runtime_rejects_missing_root_before_connect() {
    let root = tempfile::tempdir().expect("创建隔离目录");
    let error = activate_bundled_runtime(&root.path().join("missing-root"), false)
        .expect_err("根目录不存在应在连接前拒绝");
    assert!(error.contains("随包 Xberg 目录不可读"), "{error}");
}

#[test]
fn poisoned_engine_lock_is_staged_in_control_and_dispatch() {
    let engine: Arc<Mutex<Option<Engine>>> = Arc::new(Mutex::new(None));
    {
        let shared = Arc::clone(&engine);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = shared.lock().expect("上锁污染");
            panic!("synthetic poison");
        }));
    }
    let mut pipe = tempfile::tempfile().expect("创建常规文件句柄");
    let outcome = handle_control_request(
        &engine,
        &AtomicBool::new(false),
        &json!({"id":"s1","command":"broker-state"}),
        &mut pipe,
        "broker_state",
        (None, Instant::now()),
        &AtomicUsize::new(0),
    )
    .expect("控制命令应被分发");
    match outcome {
        Ok(()) => panic!("锁污染应失败"),
        Err(error) => {
            assert_eq!(error.stage, "dispatch");
            assert_eq!(error.error, "后台状态异常");
        }
    }

    let dispatched = dispatch_inference(
        &engine,
        &AtomicBool::new(false),
        &mut pipe,
        &json!({}),
        json!({"id":"e1","command":"extract"}),
        Path::new("synthetic-root"),
        Instant::now(),
    );
    match dispatched {
        Ok(_) => panic!("锁污染应失败"),
        Err(error) => {
            assert_eq!(error.stage, "engine_lock");
            assert_eq!(error.error, "共享引擎状态异常");
        }
    }
}

#[test]
fn io_deadline_constructs_and_expires_without_trapping_the_thread() {
    let guard = IoDeadline::new(Duration::from_secs(60)).expect("看门狗应可创建");
    drop(guard);
    let guard = IoDeadline::new(Duration::from_millis(1)).expect("短看门狗应可创建");
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(guard);
}
