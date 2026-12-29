//! CS-20：仅使用内存流，不访问真实中心或模型。
use super::super::super::test_stream::MemStream;
use super::super::{http, Fault};
use super::*;
use client::{BoxedStream, Connector};
use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::sync::{Arc, Condvar, Mutex};

const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
const TEXT: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer-sentinel\"}}]}\n\n";
const FINISH: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";

fn receive(response: &str) -> Outcome {
    let started = Instant::now();
    let time = http::Time::new(started + Duration::from_secs(3), &|| false, started);
    client::receive(
        BufReader::with_capacity(3, response.as_bytes()),
        started,
        &time,
        |_| {},
    )
}

#[test]
fn stream_requires_content_finish_and_done() {
    let usage =
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":34}}\n\n";
    let valid = format!("{HEAD}: heartbeat\n\n{TEXT}{FINISH}{usage}{DONE}");
    assert_eq!(receive(&valid).unwrap().output, Some(34));
    assert_eq!(receive(&valid.replace(usage, "")).unwrap().output, None);
    for s in [
        valid.replace(TEXT, ""),
        valid.replace(DONE, ""),
        valid.replace(FINISH, ""),
        valid.replace("content", "reasoning_content"),
        valid.replace("stop", "length"),
        valid.replace(TEXT, "data: {\"error\":{\"message\":\"secret\"}}\n\n"),
        valid.replace(FINISH, "data: invalid\n\n"),
        valid.replace(FINISH, &format!("{FINISH}{TEXT}")),
    ] {
        assert!(matches!(receive(&s), Err(Failure::Stream(Fault::Broken))));
    }
    assert!(matches!(
        receive("HTTP/1.1 429 Busy\r\nRetry-After: 11\r\n\r\n"),
        Err(Failure::Http(429, Some(11), client::ErrorCode::Other))
    ));
}

#[test]
fn buffered_frames_do_not_create_a_generation_interval() {
    let data = format!("{HEAD}{TEXT}{TEXT}{FINISH}{DONE}");
    let started = Instant::now();
    let time = http::Time::new(started + Duration::from_secs(3), &|| false, started);
    let sample = client::receive(data.as_bytes(), started, &time, |_| {}).unwrap();
    assert_eq!(sample.generation, Duration::ZERO);
}

#[test]
fn model_error_after_response_head_stops_refill_without_reporting_success() {
    let role = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    let error = "data: {\"error\":{\"code\":\"model_not_found\",\"message\":\"sentinel\"}}\n\n";
    let failure = receive(&format!("{HEAD}{role}{error}"));
    let mut stats = Snapshot::default();
    let _ = stats.record(1, Duration::ZERO, &failure);
    assert!(!stats.error.is_empty());
    assert_eq!((stats.success, stats.failed), (0, 1));
    assert!(!stats.lines[0].contains("sentinel"));
}

#[test]
fn global_retry_after_also_gates_a_successful_slot() {
    let now = Instant::now();
    let mut stats = Snapshot::default();
    let body = r#"{"error":{"code":"global_rate_limit"}}"#;
    let rate = receive(&format!("HTTP/1.1 429 Busy\r\nRetry-After: 11\r\nContent-Length: {}\r\n\r\n{body}", body.len()));
    let _ = stats.record_at(1, now, Duration::ZERO, &rate);
    let ok = receive(&format!("{HEAD}{TEXT}{FINISH}{DONE}"));
    let _ = stats.record_at(2, now, Duration::ZERO, &ok);
    assert_eq!(stats.retry_left(now + Duration::from_secs(1)), Duration::from_secs(10));
    assert!(stats.retry_left(now + Duration::from_secs(11)).is_zero());
}

#[test]
fn model_request_distinguishes_first_output_and_total_deadlines() {
    let request = Request::with_connector(
        "offline_fixture",
        "demo-model",
        ("center.invalid", 8317),
        Arc::new(|_, _, _, _| Err(Fault::Offline)),
    );
    for (elapsed, expected) in [
        (170, Fault::Offline),
        (180, Fault::Timeout),
        (890, Fault::Timeout),
        (900, Fault::Deadline),
    ] {
        let started = Instant::now() - Duration::from_secs(elapsed);
        let result = request.run(0, started, &|| false, |_, _| {});
        assert!(matches!(result, Err(Failure::Stream(fault)) if fault == expected));
    }
}

#[test]
fn only_output_renews_idle_wait() {
    let role = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    for (output, expected) in [
        (String::new(), 30),
        (TEXT.to_owned(), 120),
        (TEXT.replace("content", "reasoning_content"), 120),
    ] {
        let data = format!("{HEAD}{output}: heartbeat\n\n{role}{FINISH}{DONE}");
        let started = Instant::now();
        let time = http::Time::new(started + Duration::from_secs(900), &|| false, started);
        time.set_event_deadline(started + Duration::from_secs(30));
        let result = client::receive(data.as_bytes(), started, &time, |_| {});
        assert_eq!(result.is_ok(), output == TEXT);
        let left = time.remaining().unwrap();
        assert!(left > Duration::from_secs(expected - 5) && left <= Duration::from_secs(expected));
    }
}

#[test]
fn connector_failure_prefers_cancellation_only_when_it_has_occurred() {
    use std::sync::atomic::Ordering;

    for stop in [false, true] {
        let cancelled = Arc::new(AtomicBool::new(false));
        let in_connector = Arc::clone(&cancelled);
        let request = Request::with_connector(
            "offline_fixture",
            "demo-model",
            ("center.invalid", 8317),
            Arc::new(move |_, _, _, check| {
                assert!(!check());
                in_connector.store(stop, Ordering::Relaxed);
                assert_eq!(check(), stop);
                Err(Fault::Offline)
            }),
        );
        let result = request.run(
            0,
            Instant::now(),
            &|| cancelled.load(Ordering::Relaxed),
            |_, _| panic!("no connection cannot publish a preview"),
        );
        let expected = if stop { Fault::Cancelled } else { Fault::Offline };
        assert!(matches!(result, Err(Failure::Stream(fault)) if fault == expected));
    }
}

#[test]
fn only_authorization_and_model_http_failures_stop_refill() {
    use client::ErrorCode::{ModelNotFound, Other, UpstreamNotFound};
    for (code, category, terminal) in [
        (401, Other, true),
        (403, Other, true),
        (404, UpstreamNotFound, false),
        (404, Other, false),
        (404, ModelNotFound, true),
        (503, Other, false),
        (504, Other, false),
        (500, Other, false),
    ] {
        let mut stats = Snapshot::default();
        assert_eq!(
            stats.record(1, Duration::ZERO, &Err(Failure::Http(code, None, category))),
            Some(Duration::ZERO)
        );
        assert_eq!((stats.failed, stats.error.is_empty()), (1, !terminal));
        assert!(stats.lines[0].contains(&format!("HTTP {code}")));
    }
    let mut stats = Snapshot::default();
    assert_eq!(
        stats.record(1, Duration::ZERO, &Err(Failure::Stream(Fault::Broken))),
        Some(Duration::ZERO)
    );
    assert_eq!(stats.failed, 1);
    assert!(stats.error.is_empty());
}

#[test]
fn only_last_fifty_lines_and_full_round_totals() {
    let mut stats = Snapshot::default();
    assert_eq!(stats.rate(), "—");
    let result = receive(&format!("{HEAD}{TEXT}{FINISH}{DONE}"));
    for id in 1..=60 {
        stats.total += 1;
        assert!(stats.record(id, Duration::from_secs(2), &result).is_none());
    }
    assert_eq!(stats.lines.len(), 50);
    assert!(stats.lines[0].contains("#0060  B"));
    assert!(stats.lines[49].contains("#0011  A"));
    assert!(stats
        .lines
        .iter()
        .all(|line| !line.contains("answer-sentinel")));
    assert_eq!(stats.success, 60);
    assert_eq!(stats.average(), "2.000 秒");
    stats.total += 5;
    let _ = stats.record(61, Duration::ZERO, &Err(Failure::Http(403, None, client::ErrorCode::Other)));
    // CS-20：停止补发前已得出的结果，迟到入账时仍按各自结果计数。
    assert!(stats.record(62, Duration::from_secs(2), &result).is_none());
    assert_eq!(
        stats.record(63, Duration::ZERO, &Err(Failure::Http(429, Some(11), client::ErrorCode::Other))),
        Some(Duration::from_secs(11))
    );
    assert_eq!(
        stats.record(64, Duration::ZERO, &Err(Failure::Stream(Fault::Broken))),
        Some(Duration::ZERO)
    );
    assert!(stats
        .record(65, Duration::ZERO, &Err(Failure::Stream(Fault::Cancelled)))
        .is_none());
    assert_eq!(stats.rate(), "95.31%");
    assert_eq!(stats.average(), "2.000 秒");
    assert!(stats.lines[0].ends_with("取消"));
    assert!(stats.lines[2].contains("失败    HTTP 429"));
    assert!(stats.lines[3].contains("成功"));
    assert_eq!(
        (
            stats.success,
            stats.failed,
            stats.cancelled,
            stats.in_flight()
        ),
        (61, 3, 1, 0)
    );
    assert!(!stats.error.is_empty());
    for (n, name, model) in [
        ("0", "demo", "m"),
        ("33", "demo", "m"),
        ("2", "bad name", "m"),
        ("1", "demo", ""),
    ] {
        assert!(Run::start(n, name, model).is_err());
    }
}

fn until(mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !ok() {
        assert!(Instant::now() < end, "等待本机夹具超时");
        thread::sleep(Duration::from_millis(10));
    }
}

struct Pending {
    queue: Mutex<VecDeque<MemStream>>,
    ready: Condvar,
}

fn fake_connector(pending: Arc<Pending>) -> Connector {
    Arc::new(move |_, _, _, _| {
        let (client, server) = MemStream::pair();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        pending.queue.lock().unwrap().push_back(server);
        pending.ready.notify_all();
        Ok(Box::new(client) as BoxedStream)
    })
}

fn accept(pending: &Arc<Pending>) -> (MemStream, bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut queue = pending.queue.lock().unwrap();
    let mut peer = loop {
        if let Some(peer) = queue.pop_front() {
            break peer;
        }
        assert!(Instant::now() < deadline, "等待内存请求超时");
        let (guard, _) = pending
            .ready
            .wait_timeout(queue, Duration::from_millis(50))
            .unwrap();
        queue = guard;
    };
    drop(queue);
    let mut data = Vec::new();
    let mut byte = [0];
    while !data.ends_with(b"\r\n\r\n") {
        peer.read_exact(&mut byte).unwrap();
        data.push(byte[0]);
        assert!(data.len() < 4096);
    }
    let head = String::from_utf8(data).unwrap();
    assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(head.contains("Authorization: Bearer demo_trial\r\n"));
    let len: usize = head
        .lines()
        .find_map(|s| s.strip_prefix("Content-Length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; len];
    peer.read_exact(&mut body).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["model"], "demo-model");
    assert_eq!(json["stream"], true);
    assert_eq!(json["stream_options"]["include_usage"], true);
    assert_eq!(json["messages"].as_array().unwrap().len(), 1);
    let prompt = json["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("抽屉") || prompt.contains("天平"));
    (peer, prompt.contains("天平"))
}

#[test]
fn parallel_refill_cancellation_and_restart() {
    let pending = Arc::new(Pending {
        queue: Mutex::new(VecDeque::new()),
        ready: Condvar::new(),
    });
    let launch = |n| {
        // target 仅用于请求头 Host；实际连通由 fake_connector 内存端点替代。
        Run::launch(
            n,
            Request::with_connector(
                "demo_trial",
                "demo-model",
                ("center.invalid", 8317),
                fake_connector(Arc::clone(&pending)),
            ),
        )
        .unwrap()
    };
    // CS-20：连接到达顺序不代表请求序号。先完成唯一的 B，再完成一个 A。
    let three = launch(3);
    let mut batch = std::array::from_fn::<_, 3, _>(|_| accept(&pending));
    batch.sort_by_key(|(_, is_a)| *is_a);
    assert_eq!(batch.each_ref().map(|p| p.1), [false, true, true]);
    for (index, expected_a) in [false, true].into_iter().enumerate() {
        write!(batch[index].0, "{HEAD}{TEXT}{FINISH}{DONE}").unwrap();
        let (peer, is_a) = accept(&pending);
        assert_eq!(is_a, expected_a);
        batch[index] = (peer, is_a);
        let stats = three.snapshot();
        assert_eq!((stats.total, stats.in_flight()), (4 + index as u64, 3));
    }
    three.stop();
    until(|| three.finished());
    let stats = three.snapshot();
    assert_eq!((stats.success, stats.cancelled, stats.failed), (2, 3, 0));
    drop(batch);
    drop(three);

    let run = launch(2);
    let (mut first, a) = accept(&pending);
    let (_held, b) = accept(&pending);
    assert_ne!(a, b);
    assert_eq!(run.snapshot().in_flight(), 2);
    write!(first, "{HEAD}{TEXT}{FINISH}{DONE}").unwrap();
    let (mut third, is_a) = accept(&pending);
    assert!(is_a);
    write!(third, "HTTP/1.1 429 Busy\r\nRetry-After: 60\r\n\r\n").unwrap();
    until(|| run.snapshot().failed == 1);
    run.stop();
    until(|| run.finished());
    let stats = run.snapshot();
    assert_eq!(
        (stats.total, stats.success, stats.failed, stats.cancelled),
        (3, 1, 1, 1)
    );
    assert_eq!(stats.in_flight(), 0);
    assert_eq!(run.snapshot().elapsed, stats.elapsed);
    drop(run);
    let next = launch(1);
    let (mut peer, is_a) = accept(&pending);
    assert!(is_a);
    write!(peer, "HTTP/1.1 403 Forbidden\r\n\r\n").unwrap();
    until(|| next.finished());
    let stats = next.snapshot();
    assert_eq!((stats.total, stats.failed, stats.lines.len()), (1, 1, 1));
    assert!(stats.error.contains("白名单"));
}

#[test]
fn preview_tracks_current_request_and_truncates_long_output() {
    let mut preview = Preview::default();
    preview.update(7, "think", "ans");
    assert_eq!(
        (
            preview.id,
            preview.thinking.as_str(),
            preview.answer.as_str()
        ),
        (7, "think", "ans")
    );
    // 流式进行中的新编号不切换预览。
    preview.update(8, "other", "other");
    assert_eq!(preview.id, 7);
    preview.ended = true;
    preview.update(8, "t2", "a2");
    assert_eq!(
        (
            preview.id,
            preview.thinking.as_str(),
            preview.answer.as_str()
        ),
        (8, "t2", "a2")
    );

    let mut text = String::new();
    Preview::append(&mut text, &"a".repeat(9000));
    assert!(text.len() <= 8192);
    Preview::append(&mut text, "tail");
    assert!(text.ends_with("tail"));
    assert!(text.len() <= 8192);
    let mut text = "x".repeat(8000);
    Preview::append(&mut text, &"y".repeat(500));
    assert!(text.len() <= 8192);
    assert!(text.ends_with(&"y".repeat(500)));
}
