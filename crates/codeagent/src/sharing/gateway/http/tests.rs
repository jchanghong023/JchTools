#![allow(clippy::unwrap_used)]

use super::*;
use std::io::{self, Cursor};

fn time(deadline: Instant, cancel: &dyn Fn() -> bool) -> Time<'_> {
    Time::new(deadline, cancel, Instant::now())
}

#[test]
fn time_priority_cancel_then_deadline_then_event() {
    let now = Instant::now();
    let cancelled = time(now + Duration::from_secs(60), &|| true);
    assert_eq!(cancelled.check(), Err(Fault::Cancelled));
    let expired = time(now, &|| false);
    assert_eq!(expired.check(), Err(Fault::Deadline));
    let fresh = time(now + Duration::from_secs(60), &|| false);
    assert!(fresh.check().is_ok());
    assert!(fresh.remaining().unwrap() >= Duration::from_millis(1));
    fresh.set_event_deadline(now);
    assert_eq!(fresh.check(), Err(Fault::Timeout));
    fresh.activity(Instant::now());
    assert!(fresh.check().is_ok());
    assert_eq!(
        fresh.io_fault(&io::Error::new(io::ErrorKind::BrokenPipe, "x")),
        Fault::Broken
    );
    assert_eq!(
        fresh.io_fault(&io::Error::new(io::ErrorKind::TimedOut, "x")),
        Fault::Timeout
    );
    assert_eq!(
        fresh.io_fault(&io::Error::new(io::ErrorKind::WouldBlock, "x")),
        Fault::Timeout
    );
    let cancelled2 = time(now + Duration::from_secs(60), &|| true);
    assert_eq!(
        cancelled2.io_fault(&io::Error::new(io::ErrorKind::BrokenPipe, "x")),
        Fault::Cancelled
    );
}

#[test]
fn retry_after_parses_seconds_and_http_dates() {
    assert_eq!(retry_after("11"), Some(11));
    assert_eq!(retry_after("0"), Some(0));
    assert_eq!(retry_after("060"), Some(60));
    assert_eq!(retry_after(""), None);
    assert_eq!(retry_after("-1"), None);
    assert_eq!(retry_after("soon"), None);
    assert_eq!(retry_after("99999999999999999999999999"), None);
    let future = (chrono::Utc::now().timestamp() + 3600).to_string();
    let _ = future;
    let date = chrono::DateTime::parse_from_rfc2822("Wed, 01 Jan 2031 00:00:00 GMT").unwrap();
    assert!(retry_after(&date.to_rfc2822()).is_some_and(|v| v > 0));
    let past = chrono::DateTime::parse_from_rfc2822("Wed, 01 Jan 2020 00:00:00 GMT").unwrap();
    assert_eq!(retry_after(&past.to_rfc2822()), Some(0));
}

#[test]
fn model_missing_only_for_exact_code() {
    assert!(model_missing(
        &serde_json::json!({"code":"model_not_found"})
    ));
    assert!(!model_missing(&serde_json::json!({"code":"other"})));
    assert!(!model_missing(&serde_json::json!({})));
    assert!(!model_missing(&serde_json::Value::Null));
}

fn with_headers<R>(text: &str, check: impl FnOnce(&[httparse::Header<'_>]) -> R) -> R {
    let mut slots = [httparse::EMPTY_HEADER; 8];
    let mut response = httparse::Response::new(&mut slots);
    response.parse(text.as_bytes()).unwrap();
    check(response.headers)
}

#[test]
fn header_lookup_rejects_duplicates_and_bad_utf8() {
    with_headers("HTTP/1.1 200 OK\r\nX-One: a\r\n\r\n", |single| {
        assert_eq!(header(single, "x-one").unwrap(), Some("a"));
        assert_eq!(header(single, "missing").unwrap(), None);
    });
    with_headers(
        "HTTP/1.1 200 OK\r\nX-One: a\r\nX-One: b\r\n\r\n",
        |duplicate| {
            assert_eq!(header(duplicate, "X-ONE"), Err(Fault::Broken));
        },
    );
    let bad = vec![httparse::Header {
        name: "X-Bad",
        value: &[0xff, 0xfe],
    }];
    assert_eq!(header(&bad, "x-bad"), Err(Fault::Broken));
    with_headers("HTTP/1.1 200 OK\r\nX-Pad:   spaced   \r\n\r\n", |padded| {
        assert_eq!(header(padded, "x-pad").unwrap(), Some("spaced"));
    });
}

#[test]
fn framing_selects_length_chunked_and_close() {
    let with = |text: &str, expected: Result<Framing, Fault>| {
        with_headers(&format!("HTTP/1.1 200 OK\r\n{text}\r\n"), |headers| {
            let actual = framing(headers);
            match (actual, expected) {
                (Ok(Framing::Length(a)), Ok(Framing::Length(e))) => assert_eq!(a, e),
                (Ok(Framing::Chunked(a, b)), Ok(Framing::Chunked(e, f))) => {
                    assert_eq!((a, b), (e, f));
                }
                (Ok(Framing::Close), Ok(Framing::Close)) => {}
                (Err(a), Err(e)) => assert_eq!(a, e),
                _ => panic!("framing mismatch"),
            }
        });
    };
    with("Content-Length: 5\r\n", Ok(Framing::Length(5)));
    with(
        "Transfer-Encoding: chunked\r\n",
        Ok(Framing::Chunked(0, false)),
    );
    with("", Ok(Framing::Close));
    with("Content-Length: x\r\n", Err(Fault::Broken));
    with("Content-Length: \r\n", Err(Fault::Broken));
    with("Transfer-Encoding: gzip\r\n", Err(Fault::Broken));
    with(
        "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
        Err(Fault::Broken),
    );
}

fn read_body(headers_text: &str, body: &[u8]) -> Result<Vec<u8>, Fault> {
    let text = format!("HTTP/1.1 200 OK\r\n{headers_text}\r\n");
    let mut slots = [httparse::EMPTY_HEADER; 8];
    let mut response = httparse::Response::new(&mut slots);
    response.parse(text.as_bytes()).unwrap();
    let mut reader = Body {
        inner: Cursor::new(body.to_vec()),
        framing: framing(response.headers)?,
        chunk_header: Vec::new(),
    };
    let mut out = Vec::new();
    reader.read_to_end(&mut out).map_err(|_| Fault::Broken)?;
    Ok(out)
}

#[test]
fn body_reads_length_close_and_chunked_with_extensions() {
    assert_eq!(
        read_body("Content-Length: 5\r\n", b"helloextra").unwrap(),
        b"hello"
    );
    assert_eq!(read_body("", b"all").unwrap(), b"all");
    let chunked = b"5;ext=1\r\nhello\r\n0\r\nTrailer: x\r\n\r\nignored";
    assert_eq!(
        read_body("Transfer-Encoding: chunked\r\n", chunked).unwrap(),
        b"hello"
    );
    assert!(read_body("Content-Length: 9\r\n", b"short").is_err());
    assert!(read_body("Transfer-Encoding: chunked\r\n", b"zz\r\nhello\r\n").is_err());
    assert!(read_body("Transfer-Encoding: chunked\r\n", b"5\r\nhelloXX0\r\n\r\n").is_err());
}

#[test]
fn response_maps_statuses_and_error_bodies() {
    let now = Instant::now();
    let parse = |text: &str| {
        let t = time(now + Duration::from_secs(10), &|| false);
        response(Cursor::new(text.as_bytes()), &t, &mut None).map(|mut r| {
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            out
        })
    };
    assert_eq!(
        parse("HTTP/1.1 401 X\r\nContent-Length: 0\r\n\r\n"),
        Err(Fault::Auth)
    );
    for body in [
        r#"{"error":{"message":"input too long, exceed max input length, max input length: 344064, current input length: 344623, need_model_switch: false"}}"#,
        r#"{"max_input_length":344064,"current_input_length":344623}"#,
    ] {
        assert_eq!(
            parse(&format!("HTTP/1.1 413 X\r\nContent-Length: {}\r\n\r\n{body}", body.len())),
            Err(Fault::TooLarge(InputLimit::Tokens { max: 344064, current: 344623 }))
        );
    }
    for body in ["not JSON", r#"{"error":{"max_input_length":20,"current_input_length":10}}"#] {
        assert_eq!(
            parse(&format!("HTTP/1.1 413 X\r\nContent-Length: {}\r\n\r\n{body}", body.len())),
            Err(Fault::TooLarge(InputLimit::Unknown))
        );
    }
    assert_eq!(
        parse("HTTP/1.1 403 X\r\nContent-Length: 0\r\n\r\n"),
        Err(Fault::Forbidden)
    );
    assert_eq!(
        parse("HTTP/1.1 408 X\r\nContent-Length: 0\r\n\r\n"),
        Err(Fault::Timeout)
    );
    assert_eq!(
        parse("HTTP/1.1 404 X\r\nContent-Length: 2\r\n\r\n{}"),
        Err(Fault::UpstreamNotFound)
    );
    assert_eq!(
        parse("HTTP/1.1 400 X\r\nContent-Length: 36\r\n\r\n{\"error\":{\"code\":\"model_not_found\"}}"),
        Err(Fault::UnknownModel)
    );
    assert_eq!(
        parse("HTTP/1.1 429 X\r\nContent-Length: 40\r\n\r\n{\"error\":{\"code\":\"node_quota_exceeded\"}}"),
        Err(Fault::Quota(None))
    );
    assert_eq!(
        parse("HTTP/1.1 429 X\r\nRetry-After: 7\r\nContent-Length: 2\r\n\r\n{}"),
        Err(Fault::Rate(Some(7)))
    );
    assert_eq!(
        parse("HTTP/1.1 500 X\r\nContent-Length: 0\r\n\r\n"),
        Err(Fault::Broken)
    );
    assert_eq!(parse("HTTP/1.1 200 OK\r\n\r\n"), Err(Fault::Broken));
}

#[test]
fn first_output_timeout_during_error_details_keeps_confirmed_rejection() {
    struct SlowBody(Cursor<Vec<u8>>, Instant);

    impl Read for SlowBody {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.0.position() == 0 {
                self.0.read(bytes)
            } else {
                std::thread::sleep(self.1.saturating_duration_since(Instant::now()));
                Err(io::ErrorKind::TimedOut.into())
            }
        }
    }

    for (status, expected) in [
        (413, Fault::TooLarge(InputLimit::Unknown)),
        (429, Fault::Rate(Some(30))),
    ] {
        for total_expires in [false, true] {
            let now = Instant::now();
            let cutoff = now + Duration::from_millis(50);
            let deadline = if total_expires { cutoff } else { now + Duration::from_secs(5) };
            let time = Time::new(deadline, &|| false, now);
            time.set_event_deadline(if total_expires {
                now + Duration::from_secs(5)
            } else {
                cutoff
            });
            let head = format!("HTTP/1.1 {status} Error\r\nRetry-After: 30\r\nContent-Length: 500\r\n\r\n{{");
            let input = SlowBody(Cursor::new(head.into_bytes()), cutoff);
            let result = response(
                std::io::BufReader::new(Bounded(input, &time)),
                &time,
                &mut None,
            );
            assert_eq!(
                result.err(),
                Some(if total_expires { Fault::Deadline } else { expected })
            );
        }
    }
}

#[test]
fn bounded_io_retries_transient_errors_but_checks_cancellation_between_reads() {
    struct Polling<'a> {
        pending: usize,
        stop: Option<&'a Cell<bool>>,
    }

    impl Read for Polling<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let error = match self.pending {
                3 => io::ErrorKind::Interrupted,
                2 => io::ErrorKind::WouldBlock,
                1 => io::ErrorKind::TimedOut,
                _ => {
                    bytes[0] = 42;
                    return Ok(1);
                }
            };
            self.pending -= 1;
            if let Some(stop) = self.stop {
                stop.set(true);
            }
            Err(error.into())
        }
    }

    let now = Instant::now();
    let stopped = Cell::new(false);
    let cancel = || stopped.get();
    let t = time(now + Duration::from_secs(10), &cancel);
    let mut buf = [0];
    let mut input = Bounded(Polling { pending: 3, stop: None }, &t);
    input.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [42]);

    let mut input = Bounded(Polling { pending: 1, stop: Some(&stopped) }, &t);
    let error = input.read_exact(&mut buf).unwrap_err();
    assert_eq!(t.io_fault(&error), Fault::Cancelled);
}

#[test]
fn structured_node_reset_is_used_only_without_an_explicit_retry_after() {
    for (reset, header, expected) in [
        (serde_json::json!(0), "", Fault::Quota(Some(0))),
        (serde_json::json!("2000-01-01T00:00:00Z"), "", Fault::Quota(Some(0))),
        (serde_json::json!("invalid"), "", Fault::Quota(None)),
        (serde_json::json!("invalid"), "Retry-After: 17\r\n", Fault::Quota(Some(17))),
    ] {
        let body = serde_json::json!({"error":{"code":"node_quota_exhausted","reset_at":reset}});
        let body = body.to_string();
        let text = format!(
            "HTTP/1.1 429 Too Many Requests\r\n{header}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let t = time(Instant::now() + Duration::from_secs(2), &|| false);
        assert_eq!(response(Cursor::new(text.as_bytes()), &t, &mut None).err(), Some(expected));
    }

    let t = time(Instant::now() + Duration::from_secs(2), &|| false);
    let truncated = b"HTTP/1.1 429 Busy\r\nContent-Length: 999\r\n\r\n{}";
    assert_eq!(
        response(Cursor::new(truncated.as_slice()), &t, &mut None).err(),
        Some(Fault::Rate(None))
    );
    let mut slots = [httparse::EMPTY_HEADER; 2];
    assert_eq!(
        parse_head(b"HTTP/1.1 200 OK\r\n", &mut slots, &t).err(),
        Some(Fault::Broken)
    );
}

#[test]
fn sse_parser_handles_bom_crlf_cr_and_multiline_data() {
    let now = Instant::now();
    let t = time(now + Duration::from_secs(10), &|| false);
    let mut input = Cursor::new(
        "\u{feff}data: one\r\ndata: two\r\n\r\ndata: single\r\rdata: after-cr\n\n".as_bytes(),
    );
    let mut sse = Sse::default();
    assert_eq!(sse.next(&mut input, &t).unwrap(), b"one\ntwo");
    assert_eq!(sse.next(&mut input, &t).unwrap(), b"single");
    assert_eq!(sse.next(&mut input, &t).unwrap(), b"after-cr");
}

#[test]
fn sse_parser_rejects_eof_mid_event() {
    let now = Instant::now();
    let t = time(now + Duration::from_secs(10), &|| false);
    let mut input = Cursor::new(b"data: never-terminated".as_slice());
    let mut sse = Sse::default();
    assert_eq!(sse.next(&mut input, &t), Err(Fault::Broken));
}
