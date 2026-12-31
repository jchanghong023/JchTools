use super::super::{test_stream::MemStream, Advert, Endpoint, Event, Job, Report, Sample};
use super::*;
use std::io::{Read, Write};

fn exchange(rt: &Arc<Runtime>, request: &str, stop: bool, finished_writing: bool) -> String {
    let (mut client, server) = MemStream::pair();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client.write_all(request.as_bytes()).unwrap();
    if finished_writing {
        client.shutdown_write().unwrap();
    }
    serve(server, rt.clone(), Arc::new(AtomicBool::new(stop)), "192.0.2.1").unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    // 101 后是二进制 WebSocket 帧，只有握手响应头属于 HTTP 文本。
    if reply.starts_with(b"HTTP/1.1 101 ") {
        let end = reply.windows(4).position(|s| s == b"\r\n\r\n").expect("握手响应头不完整");
        reply.truncate(end + 4);
    }
    String::from_utf8(reply).unwrap()
}

fn response(raw: &str, status: &str) -> Value {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    assert_eq!(head.split_ascii_whitespace().nth(1), Some(status), "{raw}");
    assert!(head.contains(&format!("Content-Length: {}", body.len())));
    serde_json::from_str(body).unwrap()
}

#[test]
fn listener_continues_after_would_block_and_closes_after_fatal_accept_error() {
    let (rt, _root) = tests::runtime();
    let stop = Arc::new(AtomicBool::new(false));
    let (mut peer, socket) = MemStream::pair();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    peer.write_all(b"GET /internal/health HTTP/1.1\r\n\r\n").unwrap();

    let mut requests = [
        Err(io::ErrorKind::WouldBlock.into()),
        Err(io::ErrorKind::ConnectionReset.into()),
        Err(io::ErrorKind::Interrupted.into()),
        Ok((socket, SocketAddr::from(([192, 0, 2, 1], 1000)))),
    ].into_iter();
    let mut raw = String::new();
    listen_with(
        || {
            requests.next().unwrap_or_else(|| {
                let mut reader = std::io::BufReader::new(&mut peer);
                use std::io::BufRead;
                let mut head = String::new();
                let mut size = 0;
                loop {
                    head.clear();
                    assert!(reader.read_line(&mut head).unwrap() > 0);
                    raw.push_str(&head);
                    if head == "\r\n" {
                        break;
                    }
                    if let Some(value) = head.strip_prefix("Content-Length: ") {
                        size = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                raw.push_str(std::str::from_utf8(&body).unwrap());
                Err(io::ErrorKind::InvalidInput.into())
            })
        },
        &rt,
        &stop,
        |socket| socket.set_nonblocking(false),
        |_| (),
    );
    assert!(stop.load(Ordering::Acquire));
    assert_eq!(response(&raw, "200")["status"], "ok");
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn center_query_routes_keep_operational_data_and_models_distinct() {
    let (rt, _root) = tests::runtime();
    let cfg = rt.catalog();
    let request = |path| exchange(&rt, &format!("GET {path} HTTP/1.1\r\n\r\n"), false, true);
    assert_eq!(response(&request("/internal/allowlist"), "200"), json!(["allowed"]));
    register_upstream(&rt);
    let health = response(&request("/internal/health"), "200");
    assert_eq!(health["catalog"], serde_json::to_value(cfg.as_ref()).unwrap());
    assert_eq!(health["models"][&cfg.model], 1);
    assert_eq!(health["accepting"], true);
    let _ = rt.node.intake.phase(jchtools_foundation::app_exit::Phase::Prepare);
    let paused = response(&request("/internal/health"), "200");
    assert_eq!(paused["status"], "ok");
    assert_eq!(paused["catalog"], health["catalog"]);
    assert_eq!(paused["models"][&cfg.model], 0);
    assert_eq!(paused["accepting"], false);
    let _ = rt.node.intake.phase(jchtools_foundation::app_exit::Phase::Cancel);
    assert_eq!(response(&request("/internal/health"), "200"), health);
    let monitor = response(&request("/internal/monitor"), "200");
    assert_eq!(monitor[1].as_array().unwrap().len(), 1);
    let usage = response(&request("/internal/usage"), "200");
    serde_json::from_value::<Snapshot>(usage).unwrap();
    let request = "GET /v1/models HTTP/1.1\r\nAuthorization: Bearer allowed\r\n\r\n";
    assert_eq!(response(&exchange(&rt, request, false, true), "200")["data"][0]["id"], cfg.model);
    assert_eq!(response(&exchange(&rt, request, true, true), "503")["error"]["code"], "service_unavailable");
}

#[test]
fn body_upload_obeys_total_deadline_stop_and_io_errors() {
    let (mut client, mut peer) = MemStream::pair();
    peer.write_all(b"ab").unwrap();
    let mut body = [0u8; 2];
    read_body(
        &mut client,
        &mut body,
        Instant::now() + Duration::from_secs(2),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(&body, b"ab");
    let mut pending = [0u8; 1];
    let error = read_body(
        &mut client,
        &mut pending,
        Instant::now() + Duration::from_millis(30),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(matches!(error, UploadFailure::Deadline));
    let stopped = AtomicBool::new(true);
    let error = read_body(
        &mut peer,
        &mut pending,
        Instant::now() + Duration::from_secs(1),
        &stopped,
    )
    .unwrap_err();
    assert!(matches!(error, UploadFailure::Stopped));
    drop(peer);
    let error = read_body(
        &mut client,
        &mut pending,
        Instant::now() + Duration::from_secs(1),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(matches!(error, UploadFailure::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof));

    #[derive(Clone, Copy)]
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl super::super::wire::websocket::ConnStream for Broken {
        fn prepare(&mut self) -> Result<(), Fault> {
            Ok(())
        }
        fn shutdown_both(&mut self) {}
        fn set_read_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
        fn set_write_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
        fn shutdown_write(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn clone_stream(&self) -> io::Result<Self> {
            Ok(*self)
        }
        fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
    let error = read_body(
        &mut Broken,
        &mut pending,
        Instant::now() + Duration::from_secs(1),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(matches!(error, UploadFailure::Io(error) if error.kind() == io::ErrorKind::PermissionDenied));
}

#[test]
fn accepted_upload_at_deadline_receives_json_timeout_without_dispatch() {
    let (rt, root) = tests::runtime();
    register_upstream(&rt);
    let (mut client, server) = MemStream::pair();
    client
        .write_all(b"POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: 200\r\n\r\n{")
        .unwrap();
    client.shutdown_write().unwrap();
    serve_request(server, rt, Arc::default(), "192.0.2.1", Instant::now()).unwrap();
    let mut raw = String::new();
    client.read_to_string(&mut raw).unwrap();
    assert_eq!(response(&raw, "504")["error"]["code"], "deadline_exceeded");
    let database = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    let count: u32 = database.query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 0);
}

#[test]
fn finished_non_stream_response_uses_deadline_at_final_headers() {
    let (mut client, mut server) = MemStream::pair();
    let stop = AtomicBool::new(false);
    let mut output = ChatWriter::new(&mut server, &stop, Instant::now(), Instant::now);
    respond_chat(&mut output, &json!({"choices":[]})).unwrap();
    drop(server);
    let mut raw = String::new();
    client.read_to_string(&mut raw).unwrap();
    assert_eq!(response(&raw, "504")["error"]["code"], "deadline_exceeded");
}

struct SlowClient<'a> {
    now: &'a std::cell::Cell<Instant>,
    sent: Vec<u8>,
    timeouts: std::cell::RefCell<Vec<Duration>>,
    timeout_at: Option<usize>,
    fail_after_headers: bool,
}

impl<'a> SlowClient<'a> {
    fn new(now: &'a std::cell::Cell<Instant>) -> Self {
        Self {
            now, sent: Vec::new(), timeouts: std::cell::RefCell::default(),
            timeout_at: None, fail_after_headers: false,
        }
    }
}

impl Write for SlowClient<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.fail_after_headers && self.sent.ends_with(b"\r\n\r\n") {
            self.fail_after_headers = false;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.timeout_at == Some(self.sent.len()) {
            // Winsock 超时时无法得知实际发送量；让后续任意一次重发都能被观察到。
            self.timeout_at = None;
            self.now.set(self.now.get() + *self.timeouts.borrow().last().unwrap());
            return Err(io::ErrorKind::TimedOut.into());
        }
        let count = data.len().min(3);
        self.sent.extend_from_slice(&data[..count]);
        self.now.set(self.now.get() + Duration::from_millis(10));
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for SlowClient<'_> {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}

impl ConnStream for SlowClient<'_> {
    fn prepare(&mut self) -> Result<(), Fault> {
        Ok(())
    }
    fn shutdown_both(&mut self) {}
    fn set_read_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.timeouts.borrow_mut().push(timeout.unwrap());
        Ok(())
    }
    fn shutdown_write(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn clone_stream(&self) -> io::Result<Self> {
        Ok(Self::new(self.now))
    }
    fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}

#[test]
fn socket_timeout_never_replays_or_appends_a_second_response() {
    let stop = AtomicBool::new(false);
    for budget in [Duration::from_millis(50), Duration::from_secs(30)] {
        for prefix in [0, 3] {
            let now = std::cell::Cell::new(Instant::now());
            let mut client = SlowClient::new(&now);
            client.timeout_at = Some(prefix);
            let mut output = ChatWriter::new(&mut client, &stop, now.get() + budget, || now.get());
            let result = respond_chat(&mut output, &json!({"choices":[]}));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(client.sent, &b"HTTP"[..prefix]);
            assert_eq!(client.timeouts.borrow()[0], budget.min(PROBE));
        }
    }
}

#[test]
fn stream_socket_timeout_cannot_duplicate_an_event_or_finish_marker() {
    let now = std::cell::Cell::new(Instant::now());
    let stop = AtomicBool::new(false);
    for finish in [false, true] {
        let mut client = SlowClient::new(&now);
        let mut output = ChatWriter::new(&mut client, &stop, now.get() + Duration::from_secs(30), || now.get());
        output.event(&json!("first")).unwrap();
        let first = output.stream.sent.clone();
        output.stream.timeout_at = Some(first.len());
        let result = if finish {
            output.finish_stream(Ok(()), Uuid::nil())
        } else {
            output.event(&json!("second"))
        };
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(client.sent, first);
    }
}

#[test]
fn partial_chat_writes_use_only_remaining_time_and_never_append_another_status() {
    let now = std::cell::Cell::new(Instant::now());
    let stop = AtomicBool::new(false);
    for streaming in [false, true] {
        let mut client = SlowClient::new(&now);
        let deadline = now.get() + Duration::from_millis(20);
        let mut output = ChatWriter::new(&mut client, &stop, deadline, || now.get());
        let result = if streaming {
            output.event(&json!({"choices":[]}))
        } else {
            respond_chat(&mut output, &json!({"choices":[]}))
        };
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(output.committed);
        assert_eq!(client.sent, b"HTTP/1");
        assert_eq!(*client.timeouts.borrow(), [Duration::from_millis(20), Duration::from_millis(10)]);
    }
}

#[test]
fn partial_json_body_stops_without_appending_a_timeout_response() {
    let now = std::cell::Cell::new(Instant::now());
    let stop = AtomicBool::new(false);
    let mut client = SlowClient::new(&now);
    let deadline = now.get() + Duration::from_secs(1);
    let mut output = ChatWriter::new(&mut client, &stop, deadline, || now.get());
    let result = respond_chat(&mut output, &json!({"content":"x".repeat(512)}));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    let raw = std::str::from_utf8(&client.sent).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"));
    assert!(body.starts_with("{\"content\":\"xxx"));
    assert!(!body.contains("HTTP/"));
    assert_eq!(now.get(), deadline);
}

#[test]
fn committed_events_and_terminal_frames_share_the_original_deadline() {
    let now = std::cell::Cell::new(Instant::now());
    let stop = AtomicBool::new(false);
    for terminal in [None, Some(Ok(())), Some(Err(Fault::UpstreamNotFound))] {
        let mut client = SlowClient::new(&now);
        let deadline = now.get() + Duration::from_secs(5);
        let mut output = ChatWriter::new(&mut client, &stop, deadline, || now.get());
        output.event(&json!("hello")).unwrap();
        now.set(deadline - Duration::from_millis(10));
        let result = match terminal {
            None => output.event(&json!("more")),
            Some(result) => output.finish_stream(result, Uuid::nil()),
        };
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(client.sent.ends_with(b"data: \"hello\"\n\ndat"));
    }
}

#[test]
fn chat_short_writes_complete_within_budget_and_stop_before_next_frame() {
    let now = std::cell::Cell::new(Instant::now());
    let stop = AtomicBool::new(false);
    let mut client = SlowClient::new(&now);
    let deadline = now.get() + Duration::from_secs(30);
    let mut output = ChatWriter::new(&mut client, &stop, deadline, || now.get());
    let body = json!({"choices":[]});
    respond_chat(&mut output, &body).unwrap();
    stop.store(true, Ordering::Release);
    assert!(output.write_all(b"data: [DONE]\n\n").is_err());
    assert_eq!(response(std::str::from_utf8(&client.sent).unwrap(), "200"), body);
    assert!(client.timeouts.borrow().iter().all(|timeout| *timeout <= PROBE));
}

#[test]
fn bearer_scheme_accepts_http_case_insensitivity_without_weakening_account_checks() {
    let (rt, _root) = tests::runtime();
    let get_models = |authorization: &str| {
        let request =
            format!("GET /v1/models HTTP/1.1\r\nAuthorization: {authorization}\r\n\r\n");
        exchange(&rt, &request, false, true)
    };
    for authorization in ["bearer ALLOWED", "bEaReR allowed", "BEARER  allowed"] {
        assert_eq!(
            response(&get_models(authorization), "200")["data"][0]["id"],
            rt.catalog().model,
        );
    }
    assert_eq!(
        response(&get_models("bearer unknown"), "403")["error"]["code"],
        "account_not_allowed",
    );
    for authorization in ["Basic allowed", "Bearer\tallowed", "bearer invalid.id"] {
        assert_eq!(
            response(&get_models(authorization), "401")["error"]["code"],
            "invalid_api_key",
        );
    }
}

#[test]
fn node_upgrade_is_exclusive_and_respects_maintenance() {
    let (rt, _root) = tests::runtime();
    let upgrade = "GET /internal/nodes HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    assert!(exchange(&rt, upgrade, false, true).starts_with("HTTP/1.1 101 "));
    let wrong_key = upgrade.replace("dGhlIHNhbXBsZSBub25jZQ==", "invalid");
    assert!(exchange(&rt, &wrong_key, false, true).starts_with("HTTP/1.1 400 "));
    let pipelined = format!("{upgrade}GET /internal/health HTTP/1.1\r\n\r\n");
    assert_eq!(response(&exchange(&rt, &pipelined, false, true), "404")["error"]["code"], "not_found");
    let _ = rt.node.intake.phase(jchtools_foundation::app_exit::Phase::Prepare);
    assert_eq!(response(&exchange(&rt, upgrade, false, true), "503")["error"]["code"], "service_unavailable");
}

#[test]
fn unavailable_storage_is_not_reported_as_an_empty_allowlist_or_usage_snapshot() {
    let (rt, root) = tests::runtime();
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute("DROP TABLE allowed_accounts", []).unwrap();
    for (request, code) in [
        ("GET /internal/allowlist HTTP/1.1\r\n\r\n", "allowlist_unavailable"),
        ("GET /internal/usage HTTP/1.1\r\n\r\n", "usage_unavailable"),
        ("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer allowed\r\n\r\n", "allowlist_unavailable"),
    ] {
        assert_eq!(response(&exchange(&rt, request, false, true), "503")["error"]["code"], code);
    }
}

#[test]
fn software_usage_accepts_only_protocol_fields_and_never_exposes_the_report() {
    let (rt, root) = tests::runtime();
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute("INSERT INTO allowed_account_names(account, name) VALUES ('allowed', '样例甲')", []).unwrap();
    let post = |path, body: &str| {
        exchange(
            &rt,
            &format!("POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()),
            false,
            true,
        )
    };
    let good = r#"{"account":"Demo_001","product":"\u79d2\u542f\u5de5\u5177\u7bb1","version":"1.2.3"}"#;
    let result = post(software_usage::PATH, good);
    let (head, body) = result.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 204 "));
    assert!(body.is_empty());
    for invalid in [
        r#"{"account":"other","product":"OMP"}"#,
        r#"{"account":"other","product":"OMP","version":123}"#,
        r#"{"account":"other","product":"OMP","version":" "}"#,
        r#"{"account":"other","product":"OMP","version":"1","name":"样例甲"}"#,
        r#"{"account":"other","account":"another","product":"OMP","version":"1"}"#,
        r#"{"account":"other","product":"omp","version":"1"}"#,
        r#"{"account":"other-1","product":"OMP","version":"1"}"#,
        r#"["other","OMP","1"]"#,
    ] {
        response(&post(software_usage::PATH, invalid), "400");
    }
    response(&post("/software-usage?date=2026-01-01", good), "404");
    let get = |path| exchange(&rt, &format!("GET {path} HTTP/1.1\r\n\r\n"), false, true);
    for path in ["/software-usage", "/internal/software-usage"] {
        response(&get(path), "404");
    }
    assert_eq!(response(&get("/internal/allowlist"), "200"), json!(["allowed"]));
    let saved: (String, String, String) = db.query_row(
        "SELECT account, product, version FROM software_usage_days",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(saved, ("demo_001".into(), "秒启工具箱".into(), "1.2.3".into()));
    let count: u32 = db.query_row("SELECT COUNT(*) FROM software_usage_days", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let model_attempts: u32 = db.query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0)).unwrap();
    assert_eq!(model_attempts, 0);

    db.execute("DROP TABLE software_usage_days", []).unwrap();
    assert_eq!(
        response(&post(software_usage::PATH, good), "503")["error"]["code"],
        "software_usage_unavailable"
    );
}

#[test]
fn usage_client_posts_only_the_three_fields_and_does_not_follow_redirects() {
    let (client, mut center) = MemStream::pair();
    center.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    center.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://example.invalid/\r\n\r\n").unwrap();
    let submission = software_usage::Submission {
        account: "Demo_001".into(),
        product: "秒启工具箱".into(),
        version: "1.2.3".into(),
    };
    assert_eq!(
        post_usage_stream(client, &submission, Instant::now() + Duration::from_secs(1)).unwrap(),
        307
    );
    let mut request = String::new();
    center.read_to_string(&mut request).unwrap();
    let (head, body) = request.split_once("\r\n\r\n").unwrap();
    let mut lines = head.split("\r\n");
    assert_eq!(lines.next(), Some("POST /software-usage HTTP/1.1"));
    assert_eq!(lines.next(), Some("Host: 10.242.201.214:8317"));
    assert_eq!(lines.next(), Some("Content-Type: application/json"));
    assert_eq!(lines.next(), Some(format!("Content-Length: {}", body.len()).as_str()));
    assert_eq!(lines.next(), Some("Connection: close"));
    assert_eq!(lines.next(), None);
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({"account": "Demo_001", "product": "秒启工具箱", "version": "1.2.3"})
    );

    let (client, _center) = MemStream::pair();
    assert_eq!(
        post_usage_stream(client, &submission, Instant::now()).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn cancelled_center_query_does_not_send_request() {
    let (client, mut peer) = MemStream::pair();
    let result = query_stream::<Value, _>(&Config::default(), "monitor", client, &|| true);
    assert_eq!(result, Err(Fault::Cancelled));
    let mut request = String::new();
    peer.read_to_string(&mut request).unwrap();
    assert!(request.is_empty());
}

#[test]
fn body_framing_rejects_ambiguous_lengths_and_extra_bytes() {
    let (rt, _root) = tests::runtime();
    for fields in [
        "\r\n{}",
        "Content-Length: 2\r\ncontent-length: 2\r\n\r\n{}",
        "Content-Length: 2\r\n\r\n{}trailing",
    ] {
        let request = format!("POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\n{fields}");
        let raw = exchange(&rt, &request, false, true);
        assert_eq!(response(&raw, "400")["error"]["code"], "invalid_request");
    }
    let (mut client, server) = MemStream::pair();
    client.write_all(b"POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: 8\r\n\r\n{}").unwrap();
    client.shutdown_write().unwrap();
    let error = serve(server, rt, Arc::default(), "192.0.2.1").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn http_header_budget_and_body_overread_are_distinct() {
    let (mut peer, mut reader) = MemStream::pair();
    peer.write_all(&vec![b'x'; MAX_HEAD]).unwrap();
    assert_eq!(read_head(&mut reader, Instant::now() + PROBE).unwrap_err().kind(), io::ErrorKind::InvalidData);
    let (peer, mut reader) = MemStream::pair();
    peer.shutdown_write().unwrap();
    assert_eq!(read_head(&mut reader, Instant::now() + PROBE).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

    let (client, mut peer) = MemStream::pair();
    let body = json!({"payload":"x".repeat(8192)}).to_string();
    write!(peer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}not part of JSON", body.len()).unwrap();
    let parsed = query_stream::<Value, _>(&Config::default(), "health", client, &|| false).unwrap();
    assert_eq!(parsed["payload"], "x".repeat(8192));
}

struct Upstream;

impl Endpoint for Upstream {
    fn execute(&self, job: Job, emit: &mut dyn FnMut(Event) -> bool, _: &dyn Fn() -> bool) -> Result<(), Fault> {
        let mode = job.body["messages"][0]["content"].as_str().unwrap();
        match mode {
            "rate" => return Err(Fault::Rate(Some(7))),
            "denied" => return Err(Fault::Forbidden),
            "too long" => return Err(Fault::TooLarge(crate::sharing::InputLimit::Tokens {
                max: 344064, current: 344623,
            })),
            "missing" => return Err(Fault::UpstreamNotFound),
            "deadline" => return Err(Fault::Deadline),
            _ => (),
        }
        let send = |accepted| if accepted { Ok(()) } else { Err(Fault::Cancelled) };
        send(emit(Event::Started))?;
        if mode != "empty" {
            let index = u8::from(mode == "bad aggregate");
            send(emit(Event::Chunk(json!({"choices":[{"index":index,"delta":{"content":"hello"}}]}))))?;
            if mode != "unfinished" {
                send(emit(Event::Chunk(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}))))?;
                send(emit(Event::Chunk(json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}))))?;
                send(emit(Event::Usage(crate::sharing::Totals {
                    input: 2,
                    output: 1,
                    total: 3,
                })))?;
            }
        }
        send(emit(Event::Finished(
            Sample::default(),
            match mode {
                "interrupt" => Some(Fault::Deadline),
                "model disappears" => Some(Fault::UnknownModel),
                "route disappears" => Some(Fault::UpstreamNotFound),
                _ => None,
            },
        )))
    }
}

fn register_upstream(rt: &Runtime) {
    register_endpoint(rt, "192.0.2.3", Arc::new(Upstream));
}

fn register_endpoint(rt: &Runtime, ip: &str, endpoint: Arc<dyn Endpoint>) {
    let cfg = rt.catalog();
    rt.pool.set_catalog(&cfg);
    let id = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let advert = Advert {
        id,
        models: vec![cfg.model.clone()],
        ready: true,
        capacity: 1,
        old_load: 0,
        limited: false,
        refreshing: false,
    };
    assert!(rt.pool.register(generation, advert.clone(), ip, "", endpoint));
    assert!(rt.pool.report(
        generation,
        Report {
            advert,
            versions: cfg.versions.clone(),
            proofs: [(cfg.model.clone(), 1)].into(),
            revision: 1,
        }
    ));
}

#[test]
fn failed_first_event_after_headers_never_replays_on_a_spare_node() {
    let (rt, _root) = tests::runtime();
    for ip in ["192.0.2.3", "192.0.2.4"] {
        register_endpoint(&rt, ip, Arc::new(Upstream));
    }
    let body = json!({
        "model":rt.catalog().model, "stream":true,
        "messages":[{"role":"user","content":"normal"}]
    });
    let now = std::cell::Cell::new(Instant::now());
    let mut client = SlowClient::new(&now);
    client.fail_after_headers = true;
    let error = chat(
        &mut client, &rt, &AtomicBool::new(false), "allowed", &body,
        Instant::now() + Duration::from_secs(30),
    ).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    let raw = String::from_utf8(client.sent).unwrap();
    assert!(raw.starts_with("HTTP/1.1 200 OK"));
    assert!(raw.contains("Content-Type: text/event-stream"));
    assert_eq!(raw.matches("HTTP/1.1").count(), 1);
    assert_eq!(raw.split_once("\r\n\r\n").unwrap().1, "");
    assert!(!raw.contains("[DONE]"));
    assert!(rt.pool.rows().0.ends_with("换机 0｜成功 0"));
}

#[derive(Default)]
struct UsageFirst(AtomicBool);

impl Endpoint for UsageFirst {
    fn execute(&self, job: Job, emit: &mut dyn FnMut(Event) -> bool, cancel: &dyn Fn() -> bool) -> Result<(), Fault> {
        if self.0.swap(true, Ordering::Relaxed) {
            return Upstream.execute(job, emit, cancel);
        }
        assert!(emit(Event::Started));
        assert!(emit(Event::Chunk(json!({"choices":[], "usage":null}))));
        assert!(emit(Event::Chunk(json!({"choices":[], "usage":{"total_tokens":17}}))));
        assert!(emit(Event::Finished(Sample::default(), Some(Fault::Broken))));
        Ok(())
    }
}

#[test]
fn only_visible_usage_blocks_switch_before_the_first_text_event() {
    for include in [false, true] {
        let (rt, _root) = tests::runtime();
        let endpoint = Arc::new(UsageFirst::default());
        for ip in ["192.0.2.3", "192.0.2.4"] {
            register_endpoint(&rt, ip, endpoint.clone());
        }
        let body = json!({
            "model":rt.catalog().model, "stream":true, "stream_options":{"include_usage":include},
            "messages":[{"role":"user","content":"normal"}]
        }).to_string();
        let request = format!("POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let raw = exchange(&rt, &request, false, false);
        assert!(raw.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(raw.matches("HTTP/1.1").count(), 1);
        let events = raw.split_once("\r\n\r\n").unwrap().1;
        if include {
            let frame = events.strip_prefix("data: ").unwrap().strip_suffix("\n\n").unwrap();
            let value: Value = serde_json::from_str(frame).unwrap();
            assert_eq!(value["choices"], json!([]));
            assert_eq!(value["usage"]["total_tokens"], 17);
            assert!(!events.contains("[DONE]"));
            assert!(rt.pool.rows().0.ends_with("换机 0｜成功 0"));
        } else {
            assert!(events.contains(r#""content":"hello""#));
            assert!(!events.contains("\"usage\""));
            assert!(events.ends_with("data: [DONE]\n\n"));
            assert!(rt.pool.rows().0.ends_with("换机 1｜成功 1"));
        }
    }
}

#[test]
fn chat_allowlist_changes_take_effect_without_altering_existing_usage() {
    let (rt, root) = tests::runtime();
    register_upstream(&rt);
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    let request = |account| {
        let body = json!({
            "model": rt.catalog().model,
            "messages": [{"role": "user", "content": "normal"}]
        })
        .to_string();
        exchange(
            &rt,
            &format!(
                "POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer {account}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
            false,
            true,
        )
    };

    assert_eq!(
        response(&request("ALLOWED"), "200")["choices"][0]["message"]["content"],
        "hello"
    );
    db.execute("DELETE FROM allowed_accounts WHERE account = 'allowed'", [])
        .unwrap();
    assert_eq!(
        response(&request("ALLOWED"), "403")["error"]["code"],
        "account_not_allowed"
    );
    db.execute("DROP TABLE allowed_accounts", []).unwrap();
    assert_eq!(
        response(&request("ALLOWED"), "503")["error"]["code"],
        "allowlist_unavailable"
    );

    super::super::allowlist::open_ledger(root.path()).unwrap();
    let snapshot = rt.ledger.snapshot(day()).unwrap();
    let all = &snapshot.ranges[2];
    let expected = crate::sharing::Totals {
        input: 2,
        output: 1,
        total: 3,
    };
    assert!(!snapshot.incomplete);
    assert_eq!(all.employees.len(), 1);
    assert_eq!(all.employees[0].id, "allowed");
    assert_eq!(all.employees[0].tokens, expected);
    assert_eq!(all.nodes.len(), 1);
    assert_eq!(all.nodes[0].tokens, expected);
}

#[test]
fn chat_keeps_aggregate_json_and_stream_commit_semantics() {
    let (rt, _root) = tests::runtime();
    let cfg = rt.catalog();
    register_upstream(&rt);

    let request = |mode, stream| {
        let mut body = json!({"model":cfg.model,"messages":[{"role":"user","content":mode}],"stream":stream});
        if stream {
            body["stream_options"] = json!({"include_usage":true});
        }
        let body = body.to_string();
        let request = format!("POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        exchange(&rt, &request, false, false)
    };
    let aggregate = response(&request("normal", false), "200");
    assert_eq!(aggregate["choices"][0]["message"]["content"], "hello");
    assert_eq!(aggregate["choices"][0]["finish_reason"], "stop");
    let stream = request("normal", true);
    assert!(stream.contains("Content-Type: text/event-stream"));
    assert!(stream.ends_with("data: [DONE]\n\n"));
    let frames: Vec<Value> = stream.lines().filter_map(|line| {
        let value = line.strip_prefix("data: ")?;
        (value != "[DONE]").then(|| serde_json::from_str(value).unwrap())
    }).collect();
    assert_eq!(frames[0]["choices"][0]["delta"]["content"], "hello");
    assert_eq!(frames[2]["usage"]["total_tokens"], 3);
    let interrupted = request("interrupt", true);
    assert!(interrupted.starts_with("HTTP/1.1 200 OK"));
    assert!(interrupted.contains("hello"));
    assert!(!interrupted.contains("[DONE]"));
    for (mode, stream) in [("bad aggregate", false), ("unfinished", false), ("empty", true)] {
        assert_eq!(response(&request(mode, stream), "503")["error"]["code"], "service_unavailable");
    }
    assert_eq!(response(&request("missing", false), "404")["error"]["code"], "upstream_not_found");
    let timeout = request("deadline", true);
    assert!(timeout.starts_with("HTTP/1.1 504 Gateway Timeout"));
    assert_eq!(response(&timeout, "504")["error"]["code"], "deadline_exceeded");
    let limited = request("rate", false);
    assert!(limited.contains("Retry-After: 7\r\n"));
    let error = response(&limited, "429");
    assert_eq!(error["error"]["type"], "rate_limit_error");
    assert_eq!(error["error"]["code"], "global_rate_limit");
    for stream in [true, false] {
        let result = response(&request("too long", stream), "413");
        assert_eq!(result["error"]["code"], "context_length_exceeded");
        assert_eq!(result["error"]["max_input_length"], 344064);
        assert_eq!(result["error"]["current_input_length"], 344623);
        assert_eq!(result["error"]["excess_tokens"], 559);
    }
    assert_eq!(response(&request("denied", false), "403")["error"]["code"], "permission_denied");
    let body = json!({"model":"not configured","messages":[{"role":"user","content":"hello"}]});
    let body = body.to_string();
    let unknown = format!("POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    assert_eq!(response(&exchange(&rt, &unknown, false, true), "404")["error"]["code"], "model_not_found");
}

#[test]
fn committed_stream_keeps_model_and_route_errors_distinct_without_done() {
    let (rt, _root) = tests::runtime();
    register_upstream(&rt);
    for (mode, code) in [
        ("route disappears", "upstream_not_found"),
        ("model disappears", "model_not_found"),
    ] {
        let body = json!({
            "model": rt.catalog().model,
            "messages": [{"role":"user","content":mode}],
            "stream": true
        })
        .to_string();
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer allowed\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let raw = exchange(&rt, &request, false, false);
        assert!(raw.starts_with("HTTP/1.1 200 OK"));
        assert!(!raw.contains("[DONE]"));
        let (stream, error_frame) = raw
            .strip_suffix("\n\n")
            .unwrap()
            .rsplit_once("\n\ndata: ")
            .unwrap();
        assert!(stream.contains(r#""content":"hello""#));
        let error: Value = serde_json::from_str(error_frame).unwrap();
        assert_eq!(error["error"]["code"], code);
    }
}

#[test]
fn center_probe_rejects_non_object_health_without_syncing() {
    for body in [json!([]), json!("ok"), json!(true), json!(1), Value::Null] {
        let (result, synced) = test_center_with(
            &Config::default(),
            || rusqlite::Connection::open_in_memory().map_err(|e| e.to_string()),
            |cfg, path| {
                let (client, mut peer) = MemStream::pair();
                respond(&mut peer, 200, None, &body).unwrap();
                query_stream(cfg, path, client, &|| false)
            },
            || false,
        );
        assert!(result.unwrap_err().contains("中心响应无效"));
        assert!(synced.is_none());
    }
}

#[test]
fn probe_caches_valid_catalog_even_without_nodes_and_rejects_invalid_health() {
    let root = tempfile::tempdir().unwrap();
    let cfg = Config { selected_model: "retired".into(), ..Config::default() };
    let catalog = Catalog::default().updated(&cfg);
    let stored = || {
        settings::open(root.path()).unwrap().query_row(
            "SELECT v FROM settings WHERE k='remote_catalog'", [], |row| row.get::<_, String>(0),
        ).ok().map(|value| serde_json::from_str::<Catalog>(&value).unwrap())
    };
    let probe = |status, count: Value| {
        test_center_with(
            &cfg,
            || settings::open(root.path()),
            |cfg, path| {
                let (client, mut peer) = MemStream::pair();
                let body = json!({"status":status,"catalog":catalog,"models":{(cfg.model.clone()):count}});
                respond(&mut peer, 200, None, &body).unwrap();
                query_stream(cfg, path, client, &|| false)
            },
            || false,
        )
    };
    let (result, synced) = probe("ok", json!("two"));
    assert!(synced.is_none() && result.unwrap_err().contains("中心响应无效"));
    assert!(stored().is_none());
    let (result, synced) = probe("ok", json!(0));
    assert_eq!(synced.as_deref(), Some(cfg.model.as_str()));
    assert!(result.unwrap_err().contains("暂无可用节点"));
    assert_eq!(stored().as_ref(), Some(&catalog));
    let (result, synced) = test_center_with(
        &cfg,
        || settings::open(root.path()),
        |_, _| Ok(json!({"status":"ok","accepting":false,"catalog":catalog,"models":{(&cfg.model):0}})),
        || false,
    );
    assert_eq!(synced.as_deref(), Some(cfg.model.as_str()));
    assert!(result.unwrap_err().contains("暂停接单"));
    assert_eq!(stored().as_ref(), Some(&catalog));
    let (result, synced) = probe("ok", json!(2));
    let message = result.unwrap();
    assert_eq!(synced.as_deref(), Some(cfg.model.as_str()));
    assert!(message.contains("原选择已移除") && message.contains("2 个可用节点"));
}

#[test]
fn center_probe_does_not_overwrite_a_newer_catalog_or_ignore_selected_model() {
    let root = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.selected_model = "alternate-model".into();
    cfg.models.push(cfg.selected_model.clone());
    let catalog = Catalog::default().updated(&cfg);
    let current = Catalog { serial: catalog.serial + 1, ..catalog.clone() };
    let database = settings::open(root.path()).unwrap();
    settings::cache(&database, &current, true).unwrap();
    let health = || json!({
        "status":"ok",
        "catalog":catalog,
        "models":{(cfg.model.clone()):0, (cfg.selected_model.clone()):3}
    });
    let probe = |reply: Result<Value, Fault>, center| test_center_with(
        &cfg, || settings::open(root.path()), |_, _| reply, || center,
    );
    let (result, synced) = probe(Ok(health()), false);
    assert!(synced.is_none());
    assert!(result.unwrap_err().contains("已忽略较早的结果"));
    let cached: String = database.query_row(
        "SELECT v FROM settings WHERE k='remote_catalog'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(serde_json::from_str::<Catalog>(&cached).unwrap(), current);

    let (result, synced) = probe(Ok(health()), true);
    let message = result.unwrap();
    assert_eq!(synced.as_deref(), Some(cfg.selected_model.as_str()));
    assert!(message.starts_with("3 个可用节点"));
    assert!(!message.contains("原选择已移除"));

    let (result, synced) = probe(Err(Fault::Timeout), true);
    assert!(synced.is_none() && result.unwrap_err().contains(Fault::Timeout.message()));
    let (result, synced) = probe(Ok(json!({"status":"ok","catalog":null})), true);
    assert!(synced.is_none() && result.unwrap_err().contains("未提供有效目录"));
}

#[test]
fn local_probe_reports_maintenance_invalid_selection_and_gateway_failure() {
    let mut cfg = Config::default();
    assert!(test_local_with(&cfg, true, |_, _| panic!("maintenance"), |_| panic!("maintenance"))
        .unwrap_err().contains("应用正在退出"));
    cfg.selected_model = "unconfigured".into();
    assert!(test_local_with(&cfg, false, |_, _| panic!("unconfigured"), |_| panic!("unconfigured"))
        .unwrap_err().contains("请先同步并选择中心模型"));
    cfg.selected_model.clear();
    assert!(test_local_with(&cfg, false, |_, _| panic!("not shared"), |_| Err(Fault::NoCredential))
        .unwrap_err().contains(Fault::NoCredential.message()));
    cfg.sharing = true;
    assert!(test_local_with(&cfg, false, |_, _| Ok(()), |_| panic!("shared"))
        .unwrap().contains("本机 CodeAgent 可用"));
}
