#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::io::{self, Cursor};
use std::rc::Rc;

use uuid::Uuid;

use super::*;

thread_local! {
    static MOCK: RefCell<Option<Script>> = const { RefCell::new(None) };
}

struct Script {
    response: Option<Vec<u8>>,
    request: Rc<RefCell<Vec<u8>>>,
    stall: bool,
}

fn with_mock_response<T>(response: Vec<u8>, f: impl FnOnce() -> T) -> (T, Vec<u8>) {
    with_mock(response, false, f)
}

fn with_mock<T>(response: Vec<u8>, stall: bool, f: impl FnOnce() -> T) -> (T, Vec<u8>) {
    struct Restore(Option<Script>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MOCK.replace(self.0.take());
        }
    }
    let request = Rc::new(RefCell::new(Vec::new()));
    let _restore = Restore(MOCK.replace(Some(Script {
        response: Some(response),
        request: Rc::clone(&request),
        stall,
    })));
    let result = f();
    let request = request.take();
    (result, request)
}

pub(super) struct Transport {
    input: Cursor<Vec<u8>>,
    output: Rc<RefCell<Vec<u8>>>,
    stall: bool,
}

pub(super) fn mock_transport() -> Option<Transport> {
    MOCK.with_borrow_mut(|slot| {
        let script = slot.as_mut()?;
        Some(Transport {
            input: Cursor::new(script.response.take().unwrap_or_default()),
            output: Rc::clone(&script.request),
            stall: script.stall,
        })
    })
}

impl Read for Transport {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        // 逐字节交付以覆盖 HTTP framing 和 SSE 字符同时碎片化。
        let size = bytes.len().min(1);
        match self.input.read(&mut bytes[..size]) {
            Ok(0) if self.stall && size > 0 => Err(io::ErrorKind::TimedOut.into()),
            result => result,
        }
    }
}

impl Write for Transport {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

fn json_response(status: u16, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn sse(data: &str) -> Vec<u8> {
    json_response(
        200,
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        data,
    )
}

fn chunked(data: &str) -> Vec<u8> {
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_vec();
    for part in data.as_bytes().chunks(13) {
        write!(response, "{:X};test=split\r\n", part.len()).unwrap();
        response.extend_from_slice(part);
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"0\r\n\r\n");
    response
}

fn request_json(bytes: &[u8]) -> (&str, Value) {
    let request = str::from_utf8(bytes).unwrap();
    let (head, body) = request.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(&format!("\r\nContent-Length: {}\r\n", body.len())));
    (head, serde_json::from_str(body).unwrap())
}

fn input() -> Value {
    json!({"model":"flash","messages":[{"role":"user","content":"你好"}]})
}

fn run_script(body: &Value, response: Vec<u8>) -> ((Sample, Option<Fault>, Vec<Event>), Vec<u8>) {
    with_mock_response(response, || {
        let mut events = Vec::new();
        let (sample, fault) = call(
            body,
            "local-secret",
            deadline(),
            &mut |event| {
                events.push(event);
                true
            },
            &|| false,
        );
        (sample, fault, events)
    })
}

const COMPLETE: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
    "data: [DONE]\r\n\r\n"
);

#[test]
fn fixed_url_and_headers_preserve_text_history_and_map_options() {
    // CS-04、CS-08：客户端只控制受支持的模型数据，上游仅收到本机令牌。
    let mut body = json!({"model":"codeagent/flash", "stream":false,"stream_options":{"include_usage":false},
        "messages":[{"role":"system","content":"仅使用文本"},{"role":"user","content":[{"type":"text","text":"查询"}]},
            {"role":"assistant","content":null,"reasoning_content":"分析", "tool_calls":[{"id":"call_A","type":"function","function":{"name":"lookup","arguments":"{\"k\":1}"}}]},
            {"role":"tool","tool_call_id":"call_A","content":"记录"}],
        "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}],
        "tool_choice":{"type":"function","function":{"name":"lookup"}},"n":1,
        "temperature":0.25,"top_p":0.8,"reasoning_effort":"max","max_completion_tokens":100_000});
    assert_eq!(validate(&mut body, &["flash".to_owned()]), Ok(()));
    assert_eq!(body["model"], "flash");
    let ((_, fault, _), wire) = run_script(&body, sse(COMPLETE));
    assert_eq!(fault, None);
    let (head, payload) = request_json(&wire);
    let lines: Vec<_> = head.lines().collect();
    assert_eq!(
        lines,
        [
            "POST /api/v2/chat/completions HTTP/1.1",
            "Host: snapengine.cida.cce.prod-szv-y.dragon.tools.huawei.com",
            "Content-Type: application/json",
            "Accept: text/event-stream",
            "X-Auth-Token: local-secret",
            lines[5],
            "Connection: close",
        ]
    );
    assert_eq!(
        payload,
        json!({"model":"flash","messages":body["messages"],"stream":true,
        "stream_options":{"include_usage":true},"store":false,"max_tokens":49_152,
        "thinking":{"type":"enabled"},"reasoning_effort":"max","tool_stream":true,
        "tools":body["tools"],"tool_choice":body["tool_choice"],"temperature":0.25,"top_p":0.8})
    );
}

#[test]
fn incompatible_input_never_crosses_the_transport() {
    // CS-03、CS-04、CS-08：拒绝多模态、未知生成选项和改写目标或认证。
    let models = ["flash".to_owned()];
    for (name, value) in [
        ("messages", json!([{ "role":"developer","content":"text" }])),
        (
            "messages",
            json!([{ "role":"user","content":[{"type":"image_url","image_url":{"url":"http://elsewhere"}}] }]),
        ),
        (
            "messages",
            json!([{ "role":"user","content":[{"type":"file","file":{"file_id":"file_pdf"}}] }]),
        ),
        (
            "messages",
            json!([{ "role":"assistant","tool_calls":[{"type":"function","function":{"name":"f","arguments":{}}}] }]),
        ),
        ("n", json!(2)),
        ("max_tokens", json!(0)),
        ("max_tokens", json!(1.5)),
        ("store", json!(true)),
        ("stream_options", json!({"include_usage":1})),
        ("max_tokens", json!(-1)),
        ("reasoning_effort", json!("invalid")),
        ("authorization", json!("fake-client-key")),
        ("x-auth-token", json!("fake-token")),
        ("base_url", json!("https://elsewhere")),
        ("logprobs", json!(true)),
    ] {
        let mut body = input();
        body[name] = value;
        assert_eq!(validate(&mut body, &models), Err(Fault::Invalid), "{name}");
        let ((_, fault, events), wire) = run_script(&body, sse(COMPLETE));
        assert_eq!(fault, Some(Fault::Invalid), "{name}");
        assert!(events.is_empty() && wire.is_empty());
    }
    let mut body = input();
    body["thinking"] = json!({"type":"disabled"});
    body["reasoning_effort"] = json!("low");
    assert_eq!(validate(&mut body, &models), Err(Fault::Invalid));
    body.as_object_mut().unwrap().remove("reasoning_effort");
    body["max_tokens"] = json!(1);
    body["max_completion_tokens"] = json!(2);
    assert_eq!(validate(&mut body, &models), Err(Fault::Invalid));
    assert_eq!(
        validate(&mut input(), &["Flash".to_owned()]),
        Err(Fault::UnknownModel)
    );
    let ((_, fault), wire) = with_mock_response(sse(COMPLETE), || {
        call(
            &input(),
            "token\r\nAuthorization: fake",
            deadline(),
            &mut |_| true,
            &|| false,
        )
    });
    assert_eq!(fault, Some(Fault::NoCredential));
    assert_eq!(wire, Vec::<u8>::new());
}

#[test]
fn fragmented_sse_preserves_tools_and_usage_independent_of_client_option() {
    // CS-04、CS-12、CS-16：UTF-8 跨块、交错工具、两种推理用量及流式/聚合对照。
    let stream = concat!(
        "\u{feff}: keepalive\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\r\r",
        "data: {\"created\":42,\"id\":\"hidden\",\"choices\":[\n",
        "data: {\"index\":0,\"delta\":{\"reasoning_content\":\"想\",\"tool_calls\":[{\"index\":1,\"id\":\"call_\",\"type\":\"function\",\"function\":{\"name\":\"look\",\"arguments\":\"{\\\"b\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"好\",\"tool_calls\":[{\"index\":0,\"id\":\"first\",\"function\":{\"name\":\"one\",\"arguments\":\"{}\"}},{\"index\":1,\"id\":\"B\",\"function\":{\"name\":\"up\",\"arguments\":\"\\\":1}\"}}]}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":7,\"output_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":7,\"output_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
        "data: [DONE]\r\n\r\ndata: [DONE]\r\n\r\n"
    );
    let ((sample, fault, events), _) = run_script(&input(), chunked(stream));
    assert_eq!(fault, None);
    assert!(sample.first_ms.is_some());
    let mut aggregator = Aggregator::default();
    let request = Uuid::nil();
    let mut usage_reports = Vec::new();
    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    for event in events {
        match event {
            Event::Usage(tokens) => usage_reports.push((tokens.input, tokens.output, tokens.total)),
            Event::Chunk(chunk) => {
                assert_ne!(chunk["id"], "hidden");
                aggregator.push(&chunk).unwrap();
                visible.extend(stream_chunk(chunk.clone(), request, "flash", true));
                hidden.extend(stream_chunk(chunk, request, "flash", false));
            }
            _ => (),
        }
    }
    assert_eq!(usage_reports, [(9, 7, 16)]);
    assert_eq!(hidden.len(), 4);
    assert!(hidden.iter().all(|chunk| chunk.get("usage").is_none()));
    assert_eq!(visible.len(), 5);
    let aggregate = aggregator.finish(request, "flash").unwrap();
    assert!(visible.iter().all(|chunk| chunk["id"] == aggregate["id"]
        && chunk["model"] == "flash"
        && chunk["created"] == aggregate["created"]));
    let usage = json!({"prompt_tokens":9,"completion_tokens":7,"total_tokens":16,"completion_tokens_details":{"reasoning_tokens":3}});
    assert_eq!(visible[4]["usage"], usage);
    assert_eq!(aggregate["usage"], usage);
    assert_eq!(
        aggregate["choices"][0],
        json!({"index":0,"finish_reason":"tool_calls","message":{
        "role":"assistant","content":"好","reasoning_content":"想","tool_calls":[
            {"id":"first","type":"function","function":{"name":"one","arguments":"{}"}},
            {"id":"call_B","type":"function","function":{"name":"lookup","arguments":"{\"b\":1}"}}]}})
    );
}

#[test]
fn aborted_stream_retains_reported_usage_without_success() {
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":8,",
        "\"completion_tokens_details\":{\"reasoning_tokens\":1},\"output_tokens_details\":{\"reasoning_tokens\":2}}}\n\n",
    );
    let ((sample, fault, events), _) = run_script(&input(), sse(stream));
    assert_eq!(fault, Some(Fault::Broken));
    assert!(!sample.success && sample.first_ms.is_none());
    assert!(
        matches!(events.as_slice(), [Event::Started, Event::Chunk(_), Event::Usage(tokens)] if tokens.total == 8)
    );
    let ((_, fault, events), _) = run_script(&input(), sse("data: [DONE]\n\n"));
    assert_eq!(fault, Some(Fault::Broken));
    assert!(matches!(events.as_slice(), [Event::Started]));
    let complete = format!("{stream}{COMPLETE}");
    let ((_, fault, events), _) = run_script(&input(), sse(&complete));
    assert_eq!(fault, None);
    let Some(Event::Chunk(last)) = events.last() else {
        panic!("缺少最终用量块")
    };
    assert_eq!(last["usage"]["total_tokens"], 8);
    assert_eq!(
        last["usage"]["completion_tokens_details"]["reasoning_tokens"],
        1
    );
}

#[test]
fn incomplete_tool_identity_fails_at_gateway_even_with_done_marker() {
    // CS-04、CS-07：不能让损坏的工具调用冒充成功，导致中心错过非流式换机机会。
    for tool in [
        json!({"index":0,"function":{"name":"lookup","arguments":"{}"}}),
        json!({"index":0,"id":"call_1","function":{"arguments":"{}"}}),
    ] {
        let choice = json!({"choices":[{"index":0,"delta":{"tool_calls":[tool]},"finish_reason":"tool_calls"}]});
        let stream = format!(
            "data: {choice}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":1,\"completion_tokens\":2}}}}\n\ndata: [DONE]\n\n"
        );
        let ((sample, fault, events), _) = run_script(&input(), sse(&stream));
        assert_eq!(fault, Some(Fault::Broken));
        assert!(!sample.success);
        assert!(matches!(
            events.as_slice(),
            [Event::Started, Event::Chunk(_), Event::Usage(tokens)] if tokens.total == 3
        ));
    }
}

#[test]
fn only_explicit_node_quota_is_switchable_and_redirect_is_not_followed() {
    // CS-07、CS-08：401 与权限区分，保留有效 Retry-After，不跟随重定向或泄露原始错误。
    for (code, headers, error, expected) in [
        (401, "", "{\"error\":\"raw-sensitive-body\"}", Fault::Auth),
        (
            403,
            "",
            "{\"error\":\"raw-sensitive-body\"}",
            Fault::Forbidden,
        ),
        (
            400,
            "",
            "{\"error\":\"raw-sensitive-body\"}",
            Fault::Invalid,
        ),
        (404, "", "", Fault::UpstreamNotFound),
        (
            404,
            "",
            r#"{"error":{"code":"model_not_found"}}"#,
            Fault::UnknownModel,
        ),
        (503, "", "", Fault::Broken),
        (
            302,
            "Location: https://elsewhere.invalid\r\n",
            "",
            Fault::Broken,
        ),
        (
            429,
            "Retry-After: 15\r\n",
            "{\"error\":{\"code\":\"quota_exhausted\"}}",
            Fault::Rate(Some(15)),
        ),
        (429, "Retry-After: nonsense\r\n", "", Fault::Rate(None)),
        (
            429,
            "Retry-After: Thu, 01 Jan 1970 00:00:00 GMT\r\n",
            "",
            Fault::Rate(Some(0)),
        ),
        (
            429,
            "Retry-After: 30\r\n",
            "{\"error\":{\"code\":\"node_quota_exhausted\"}}",
            Fault::Quota(Some(30)),
        ),
    ] {
        let ((_, fault, events), wire) = run_script(&input(), json_response(code, headers, error));
        assert_eq!(fault, Some(expected));
        assert!(matches!(events.as_slice(), [Event::Started]));
        assert!(!str::from_utf8(&wire).unwrap().contains("elsewhere.invalid"));
        request_json(&wire); // 若重复发送，第二个请求会成为非法 JSON 尾部。
    }
}

// CS-07、CS-14：网关路由错误没有提供模型不存在的证据。
#[test]
fn route_not_found_is_not_evidence_of_model_denial() {
    let ((_, fault, events), _) = run_script(
        &input(),
        json_response(404, "", r#"{"error":{"code":"route_not_found"}}"#),
    );
    assert_ne!(fault, Some(Fault::UnknownModel));
    assert_eq!(fault.unwrap().status(), 404);
    assert!(matches!(events.as_slice(), [Event::Started]));
}

#[test]
fn explicit_upstream_model_missing_code_is_not_a_retryable_stream_fault() {
    for reply in [
        json_response(400, "", r#"{"error":{"code":"model_not_found"}}"#),
        sse("data: {\"error\":{\"code\":\"model_not_found\"}}\n\n"),
    ] {
        let ((_, fault, events), _) = run_script(&input(), reply);
        assert_eq!(fault, Some(Fault::UnknownModel));
        assert!(matches!(events.as_slice(), [Event::Started]));
    }
}

#[test]
fn explicit_local_probe_uses_one_short_request_and_honors_deadline() {
    // CS-18：测试只发一个固定短请求，没有工具，没有认证恢复。
    let (status, wire) = with_mock_response(sse(COMPLETE), || {
        probe("flash", "test-token", deadline(), &mut |_| true, &|| false)
    });
    assert_eq!(status, Ok(()));
    let (_, body) = request_json(&wire);
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["max_tokens"], 16);
    assert!(body.get("tools").is_none());
    assert!(body.get("reasoning_effort").is_none());
    let (status, wire) = with_mock_response(json_response(401, "", ""), || {
        probe("flash", "test-token", deadline(), &mut |_| true, &|| false)
    });
    assert_eq!(status, Err(Fault::Auth));
    request_json(&wire);
    let (status, wire) = with_mock_response(sse(COMPLETE), || {
        probe(
            "flash",
            "test-token",
            Instant::now(),
            &mut |_| true,
            &|| false,
        )
    });
    assert_eq!(status, Err(Fault::Deadline));
    assert_eq!(wire, Vec::<u8>::new());
}

#[test]
fn probe_requires_a_nonempty_normal_answer_and_keeps_reported_usage_on_failure() {
    let tail = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n";
    let no_text = format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"  \",\"reasoning_content\":\"hidden\"}},\"finish_reason\":\"stop\"}}]}}\n\n{tail}");
    let content_without_done = COMPLETE.split_once("data: [DONE]").unwrap().0;
    for (reply, expected, counted) in [
        (sse(&no_text), Fault::Broken, 5),
        (sse(content_without_done), Fault::Broken, 0),
        (json_response(403, "", "{}"), Fault::Forbidden, 0),
    ] {
        let mut total = 0;
        let (result, wire) = with_mock_response(reply, || {
            probe(
                "test/exact",
                "test-token",
                deadline(),
                &mut |event| {
                    if let Event::Usage(usage) = event {
                        total = usage.total;
                    }
                    true
                },
                &|| false,
            )
        });
        assert_eq!(result, Err(expected));
        assert_eq!(total, counted);
        let (head, body) = request_json(&wire);
        assert!(head.contains("X-Auth-Token: test-token"));
        assert_eq!(body["model"], "test/exact");
        assert_eq!(
            body["messages"],
            json!([{"role":"user","content":"请回复 OK。"}])
        );
    }
    let stall =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 999\r\n\r\n"
            .to_vec();
    let (result, wire) = with_mock(stall, true, || {
        probe(
            "test/exact",
            "test-token",
            Instant::now() + Duration::from_millis(30),
            &mut |_| true,
            &|| false,
        )
    });
    assert_eq!(result, Err(Fault::Deadline));
    request_json(&wire);
}

#[test]
fn tls_exchange_sends_actual_request_and_cancellation_stops_stream() {
    // CS-04、CS-07：仅本地环回 TLS；交换实际请求、把取消传播给上游连接。
    let (client, mut server) = transport::test_pair();
    for socket in [&client.sock, &server.sock] {
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
    }
    let server = std::thread::spawn(move || {
        let mut request = Vec::new();
        let mut byte = [0; 1];
        while !request.ends_with(b"\r\n\r\n") {
            server.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let head = str::from_utf8(&request).unwrap();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let len = request.len();
        request.resize(len + length, 0);
        server.read_exact(&mut request[len..]).unwrap();
        let (event, _) = COMPLETE.split_once("data: [DONE]").unwrap();
        server.write_all(&sse(event)).unwrap();
        server.flush().unwrap();
        let shutdown = server.read(&mut byte);
        assert!(
            matches!(&shutdown, Ok(0))
                || shutdown.as_ref().is_err_and(|err| matches!(
                    err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                )),
            "客户端取消后没有关闭 TLS 连接：{shutdown:?}"
        );
        request
    });
    let started = Instant::now();
    let time = http::Time::new(deadline(), &|| false, started);
    let mut control = Call {
        emit: &mut |event| !matches!(event, Event::Chunk(_)),
        sample: Sample::default(),
        started,
        created: None,
    };
    assert_eq!(
        control.exchange(client, "sample-key", b"{}", &time),
        Err(Fault::Cancelled)
    );
    let request = server.join().unwrap();
    assert_eq!(request_json(&request).1, json!({}));
}
