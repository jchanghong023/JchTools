//! CS-20：仅使用内存流和本机隔离监听器，不访问真实中心或模型。
use super::super::{http, Fault};
use super::*;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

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
        |_, _| {},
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
    ] {
        assert!(matches!(receive(&s), Err(Failure::Stream(Fault::Broken))));
    }
    assert!(matches!(
        receive("HTTP/1.1 429 Busy\r\nRetry-After: 11\r\n\r\n"),
        Err(Failure::Http(429, Some(11)))
    ));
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
    let _ = stats.record(61, Duration::ZERO, &Err(Failure::Http(403, None)));
    // CS-20：停止补发前已得出的结果，迟到入账时仍按各自结果计数。
    assert!(stats.record(62, Duration::from_secs(2), &result).is_none());
    assert_eq!(
        stats.record(63, Duration::ZERO, &Err(Failure::Http(429, Some(11)))),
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

fn accept(listener: &TcpListener) -> (TcpStream, bool) {
    let mut socket = None;
    until(|| {
        socket = listener.accept().ok();
        socket.is_some()
    });
    let mut peer = socket.unwrap().0;
    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let launch = |n| {
        Run::launch(
            n,
            Request::new(
                "demo_trial",
                "demo-model",
                ("127.0.0.1", listener.local_addr().unwrap().port()),
            ),
        )
        .unwrap()
    };
    // CS-20：连接到达顺序不代表请求序号。先完成唯一的 B，再完成一个 A。
    let three = launch(3);
    let mut batch = std::array::from_fn::<_, 3, _>(|_| accept(&listener));
    batch.sort_by_key(|(_, is_a)| *is_a);
    assert_eq!(batch.each_ref().map(|p| p.1), [false, true, true]);
    for (index, expected_a) in [false, true].into_iter().enumerate() {
        write!(batch[index].0, "{HEAD}{TEXT}{FINISH}{DONE}").unwrap();
        let (peer, is_a) = accept(&listener);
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
    let (mut first, a) = accept(&listener);
    let (_held, b) = accept(&listener);
    assert_ne!(a, b);
    assert_eq!(run.snapshot().in_flight(), 2);
    write!(first, "{HEAD}{TEXT}{FINISH}{DONE}").unwrap();
    let (mut third, is_a) = accept(&listener);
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
    let (mut peer, is_a) = accept(&listener);
    assert!(is_a);
    write!(peer, "HTTP/1.1 403 Forbidden\r\n\r\n").unwrap();
    until(|| next.finished());
    let stats = next.snapshot();
    assert_eq!((stats.total, stats.failed, stats.lines.len()), (1, 1, 1));
    assert!(stats.error.contains("白名单"));
}
