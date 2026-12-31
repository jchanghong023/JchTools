#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::io::{self, Cursor};
use std::rc::Rc;

use uuid::Uuid;

use super::*;

pub(super) struct Transport {
    input: Cursor<Vec<u8>>,
    output: Rc<RefCell<Vec<u8>>>,
    stall: bool,
}

impl Transport {
    fn scripted(response: Vec<u8>, stall: bool) -> (Self, Rc<RefCell<Vec<u8>>>) {
        let output = Rc::new(RefCell::new(Vec::new()));
        (
            Self {
                input: Cursor::new(response),
                output: Rc::clone(&output),
                stall,
            },
            output,
        )
    }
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
    let (transport, captured) = Transport::scripted(response, false);
    let mut events = Vec::new();
    let (sample, fault) = call_with(
        |_, _| Ok(transport),
        body,
        "local-secret",
        deadline(),
        &mut |event| {
            events.push(event);
            true
        },
        &|| false,
    );
    ((sample, fault, events), captured.take())
}

fn run_controlled(
    body: &Value,
    token: &str,
    response: Vec<u8>,
) -> ((Sample, Option<Fault>), Vec<u8>) {
    let (transport, captured) = Transport::scripted(response, false);
    let result = call_with(
        |_, _| Ok(transport),
        body,
        token,
        deadline(),
        &mut |_| true,
        &|| false,
    );
    (result, captured.take())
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
    let ((_, fault), wire) =
        run_controlled(&input(), "token\r\nAuthorization: fake", sse(COMPLETE));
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
    let with_usage = json!({"model":"flash","stream":true,"stream_options":{"include_usage":true}});
    let without_usage = json!({"model":"flash","stream":true});
    let include = ClientResponse::new(&with_usage);
    let exclude = ClientResponse::new(&without_usage);
    for event in events {
        match event {
            Event::Usage(tokens) => usage_reports.push((tokens.input, tokens.output, tokens.total)),
            Event::Chunk(chunk) => {
                assert_ne!(chunk["id"], "hidden");
                aggregator.push(&chunk).unwrap();
                visible.extend(include.stream_chunk(chunk.clone(), Some(request)).unwrap());
                hidden.extend(exclude.stream_chunk(chunk, Some(request)).unwrap());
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
    for delta in [
        json!({}),
        json!({"content":"answer","tool_calls":[]}),
        json!({"tool_calls":[{"index":0,"function":{"name":"lookup","arguments":"{}"}}]}),
        json!({"tool_calls":[{"index":0,"id":"call_1","function":{"arguments":"{}"}}]}),
    ] {
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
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

#[test]
fn upstream_service_wait_is_reported_without_reclassifying_the_fault() {
    for (header, expected) in [
        ("Retry-After: 30\r\n", Some(30)),
        ("Retry-After: unknown\r\n", None),
        ("", None),
    ] {
        let ((sample, fault, _), _) = run_script(&input(), json_response(503, header, ""));
        assert_eq!(sample.retry_after, expected);
        assert_eq!(fault, Some(Fault::Broken));
    }
}

#[test]
fn reasoning_only_length_response_can_be_used_as_assistant_history() {
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let ((sample, fault, events), _) = run_script(&input(), sse(stream));
    assert_eq!(fault, None);
    assert_eq!(sample.first_ms, None);
    let mut aggregate = Aggregator::default();
    for event in events {
        if let Event::Chunk(chunk) = event {
            aggregate.push(&chunk).unwrap();
        }
    }
    let response = aggregate.finish(Uuid::nil(), "flash").unwrap();
    let history = &response["choices"][0]["message"];
    assert_eq!(history, &json!({"role":"assistant","content":null,"reasoning_content":"thinking"}));
    let mut follow_up = json!({"model":"flash","messages":[input()["messages"][0],history,
        {"role":"user","content":"continue"}]});
    assert_eq!(validate(&mut follow_up, &["flash".into()]), Ok(()));
    let ((sample, fault, _), wire) = run_script(&follow_up, sse(COMPLETE));
    assert_eq!(fault, None);
    assert!(sample.first_ms.is_some());
    assert_eq!(&request_json(&wire).1["messages"][1], history);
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
fn structured_stream_rejections_keep_request_and_rate_classification() {
    for (error, expected) in [
        (json!({"type":"invalid_request_error"}), Fault::Invalid),
        (json!({"code":"invalid_request"}), Fault::Invalid),
        (json!({"code":"global_rate_limit"}), Fault::Rate(Some(17))),
        (json!({"code":"rate_limit_exceeded"}), Fault::Rate(Some(17))),
        (json!({"code":"permission_denied"}), Fault::Forbidden),
        (json!({"message":"global_rate_limit"}), Fault::Broken),
    ] {
        let reply = json_response(
            200,
            "Content-Type: text/event-stream\r\nRetry-After: 17\r\n",
            &format!("data: {}\n\n", json!({"error":error})),
        );
        let ((_, fault, events), _) = run_script(&input(), reply);
        assert_eq!(fault, Some(expected));
        assert!(matches!(events.as_slice(), [Event::Started]));
    }
}

#[test]
fn short_probe_rejects_partial_text_but_regular_chat_preserves_finish() {
    for reason in ["length", "content_filter"] {
        let reply = COMPLETE.replace("stop", reason);
        let ((_, fault, _), _) = run_script(&input(), sse(&reply));
        assert_eq!(fault, None);
        let (status, _) = run_probe(sse(&reply), false, "flash", deadline(), &mut |_| true);
        assert_eq!(status, Err(Fault::Broken));
    }
}

fn run_probe(
    response: Vec<u8>,
    stall: bool,
    model: &str,
    deadline: Instant,
    emit: &mut dyn FnMut(Event) -> bool,
) -> (Result<(), Fault>, Vec<u8>) {
    let (transport, captured) = Transport::scripted(response, stall);
    let status = probe_with(
        |_, _| Ok(transport),
        model,
        "test-token",
        deadline,
        emit,
        &|| false,
    );
    (status, captured.take())
}

#[test]
fn explicit_local_probe_uses_one_short_request_and_honors_deadline() {
    // CS-18：测试只发一个固定短请求，没有工具，没有认证恢复。
    let (status, wire) = run_probe(sse(COMPLETE), false, "flash", deadline(), &mut |_| true);
    assert_eq!(status, Ok(()));
    let (_, body) = request_json(&wire);
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["max_tokens"], 16);
    assert!(body.get("tools").is_none());
    assert!(body.get("reasoning_effort").is_none());
    let (status, wire) = run_probe(
        json_response(401, "", ""),
        false,
        "flash",
        deadline(),
        &mut |_| true,
    );
    assert_eq!(status, Err(Fault::Auth));
    request_json(&wire);
    let (status, wire) = run_probe(sse(COMPLETE), false, "flash", Instant::now(), &mut |_| true);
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
        let (result, wire) = run_probe(reply, false, "test/exact", deadline(), &mut |event| {
            if let Event::Usage(usage) = event {
                total = usage.total;
            }
            true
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
    let (result, wire) = run_probe(
        stall,
        true,
        "test/exact",
        Instant::now() + Duration::from_millis(30),
        &mut |_| true,
    );
    assert_eq!(result, Err(Fault::Deadline));
    request_json(&wire);
}

#[test]
fn memory_exchange_sends_actual_request_and_cancellation_stops_stream() {
    // CS-04、CS-07：内存传输交换实际请求，并把消费者取消传播为连接终止。
    let (event, _) = COMPLETE.split_once("data: [DONE]").unwrap();
    let (transport, captured) = Transport::scripted(sse(event), false);
    let started = Instant::now();
    let time = http::Time::new(deadline(), &|| false, started);
    let mut control = Call {
        emit: &mut |event| !matches!(event, Event::Chunk(_)),
        sample: Sample::default(),
        started,
        created: None,
    };
    assert_eq!(
        control.exchange(transport, "sample-key", b"{}", &time),
        Err(Fault::Cancelled)
    );
    let wire = captured.take();
    let (head, body) = request_json(&wire);
    assert!(head.contains("X-Auth-Token: sample-key"));
    assert_eq!(body, json!({}));
}

#[test]
fn stopped_or_failed_exchange_does_not_claim_a_successful_sample() {
    let (sample, fault) = call_with(
        |_, _| Err::<Transport, _>(Fault::Offline),
        &input(),
        "test-token",
        deadline(),
        &mut |_| panic!("connection failure cannot emit Started"),
        &|| false,
    );
    assert_eq!(fault, Some(Fault::Offline));
    assert!(!sample.success && !sample.cancelled && sample.first_ms.is_none());

    let (transport, wire) = Transport::scripted(sse(COMPLETE), false);
    let (sample, fault) = call_with(
        |_, _| Ok(transport),
        &input(),
        "test-token",
        deadline(),
        &mut |event| {
            assert!(matches!(event, Event::Started));
            false
        },
        &|| false,
    );
    assert_eq!(fault, Some(Fault::Cancelled));
    assert!(sample.cancelled && !sample.success && sample.first_ms.is_none());
    assert!(wire.borrow().is_empty());

    struct BrokenWriter;
    impl Read for BrokenWriter {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("cannot read a response to a failed write")
        }
    }
    impl Write for BrokenWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("cannot flush a failed request")
        }
    }
    let mut events = Vec::new();
    let (sample, fault) = call_with(
        |_, _| Ok(BrokenWriter),
        &input(),
        "test-token",
        deadline(),
        &mut |event| {
            events.push(event);
            true
        },
        &|| false,
    );
    assert_eq!(fault, Some(Fault::Broken));
    assert!(!sample.success && !sample.cancelled);
    assert!(matches!(&events[..], [Event::Started]));
}

#[test]
fn gateway_preserves_usage_after_finish_but_never_emits_extra_choices() {
    let (stop, done) = COMPLETE.split_once("data: [DONE]").unwrap();
    let usage = "data: {\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\r\n\r\n";
    let extra = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"unexpected\"}}]}\r\n\r\n";
    let ((sample, fault, events), _) = run_script(
        &input(),
        sse(&format!("data:\r\n\r\n{stop}{usage}{extra}data: [DONE]{done}")),
    );
    assert_eq!(fault, Some(Fault::Broken));
    assert!(!sample.success && sample.first_ms.is_some());
    assert!(matches!(
        &events[..],
        [Event::Started, Event::Chunk(choice), Event::Usage(totals)]
            if choice["choices"][0]["delta"]["content"] == "OK" && totals.total == 5
    ));

    for reject_usage in [true, false] {
        let (transport, _) =
            Transport::scripted(sse(&format!("{stop}{usage}data: [DONE]{done}")), false);
        let mut usage_calls = 0;
        let mut usage_chunks = 0;
        let (sample, fault) = call_with(
            |_, _| Ok(transport),
            &input(),
            "test-token",
            deadline(),
            &mut |event| match event {
                Event::Usage(totals) => {
                    assert_eq!(totals.total, 5);
                    usage_calls += 1;
                    !reject_usage
                }
                Event::Chunk(choice) if choice["choices"].as_array().is_some_and(Vec::is_empty) => {
                    usage_chunks += 1;
                    false
                }
                _ => true,
            },
            &|| false,
        );
        assert_eq!(fault, Some(Fault::Cancelled));
        assert!(sample.cancelled && !sample.success);
        assert_eq!((usage_calls, usage_chunks), (1, u32::from(!reject_usage)));
    }
}

#[test]
fn upstream_metadata_is_sanitized_without_losing_refusal_or_token_details() {
    let stream = concat!(
        "data: {\"created\":\"bogus\",\"choices\":[]}\n\n",
        "data: {\"created\":123,\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"declined\",\"extra\":\"hidden\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"delta\":null}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":2},\"output_tokens_details\":{\"reasoning_tokens\":1}}}\n\n",
        "data: [DONE]\n\n"
    );
    let ((sample, fault, events), _) = run_script(&input(), sse(stream));
    assert!(sample.success);
    assert_eq!(fault, None);
    let mut aggregate = Aggregator::default();
    for event in events {
        if let Event::Chunk(chunk) = event {
            aggregate.push(&chunk).unwrap();
        }
    }
    let response = aggregate.finish(Uuid::nil(), "flash").unwrap();
    assert_eq!(response["created"], 123);
    assert_eq!(
        response["choices"][0]["message"],
        json!({"role":"assistant","content":null,"refusal":"declined"})
    );
    assert_eq!(
        response["usage"],
        json!({
            "prompt_tokens":5,
            "completion_tokens":3,
            "total_tokens":8,
            "prompt_tokens_details":{"cached_tokens":2},
            "completion_tokens_details":{"reasoning_tokens":1}
        })
    );
}

#[test]
fn malformed_choice_or_tool_fields_aborts_gateway_without_forwarding_the_event() {
    for choices in [
        json!([{"index":0,"delta":{"role":"system"}}]),
        json!([{"index":0,"delta":{"content":12}}]),
        json!([{"index":0,"delta":{"tool_calls":[{"index":0,"type":"invalid"}]}}]),
        json!([{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":[]}}]}}]),
        json!([{"index":0,"delta":{}},{"index":0,"delta":{}}]),
    ] {
        let body = format!("data: {}\n\n{COMPLETE}", json!({"choices":choices}));
        let ((sample, fault, events), _) = run_script(&input(), sse(&body));
        assert_eq!(fault, Some(Fault::Broken));
        assert!(!sample.success);
        assert!(matches!(&events[..], [Event::Started]));
    }
}

#[test]
fn gateway_validates_named_tool_choice_and_normalizes_optional_history() {
    let mut body = json!({
        "model":"codeagent/flash",
        "messages":[
            {"role":"assistant","content":"earlier","name":null,"tool_calls":[]},
            {"role":"user","content":"retry","name":null}
        ],
        "tools":[{"type":"function","function":{"name":"search"}}],
        "tool_choice":{"type":"function","function":{"name":"search"}},
        "thinking":{"type":"enabled"}
    });
    assert_eq!(
        validate(&mut body, &["other".into()]),
        Err(Fault::UnknownModel)
    );
    assert_eq!(validate(&mut body, &["flash".into()]), Ok(()));
    assert_eq!(
        body["messages"][0],
        json!({"role":"assistant","content":"earlier"})
    );
    assert_eq!(body["messages"][1], json!({"role":"user","content":"retry"}));

    let ((_, fault, _), wire) = run_script(&body, sse(COMPLETE));
    assert_eq!(fault, None);
    let (_, payload) = request_json(&wire);
    assert_eq!(payload["tool_choice"], body["tool_choice"]);
    assert_eq!(payload["reasoning_effort"], "high");
    body["tool_choice"] = json!("arbitrary");
    assert_eq!(validate(&mut body, &["flash".into()]), Err(Fault::Invalid));
}

#[test]
fn has_output_and_milliseconds_edge_cases() {
    assert!(!has_output(&json!({})));
    assert!(!has_output(&json!({"choices":[{"delta":{}}]})));
    assert!(!has_output(
        &json!({"choices":[{"delta":{"tool_calls":[]}}]})
    ));
    assert!(has_output(&json!({"choices":[{"delta":{"content":"x"}}]})));
    assert!(has_output(
        &json!({"choices":[{"delta":{"reasoning_content":"x"}}]})
    ));
    assert!(has_output(&json!({"choices":[{"delta":{"refusal":"x"}}]})));
    assert!(has_output(
        &json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{}"}}]}}]})
    ));
    assert_eq!(milliseconds(Duration::ZERO), 0);
    assert_eq!(milliseconds(Duration::from_millis(1500)), 1500);
    assert_eq!(
        milliseconds(Duration::from_millis(u128::from(u64::MAX) as u64)),
        u64::MAX
    );
}
