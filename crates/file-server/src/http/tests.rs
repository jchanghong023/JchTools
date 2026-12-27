use super::*;
use std::{cell::Cell, io::Cursor, rc::Rc};
use std::sync::{Arc, Mutex};

const PATH: &str = "C:\\private-dir\\记录 final%.bin";
const GET: &str = "GET /report HTTP/1.1\r\nHost: 192.0.2.1\r\n\r\n";

struct Connection<'a> {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
    read_limit: usize,
    write_limit: usize,
    fail_read: Option<io::ErrorKind>,
    fail_after: Option<usize>,
    on_write: Option<Box<dyn FnOnce() + 'a>>,
    probe: Option<Box<dyn Fn() -> io::Result<()> + 'a>>,
}

impl Connection<'_> {
    fn new(request: &str) -> Self {
        Self {
            input: Cursor::new(request.as_bytes().to_vec()),
            output: Vec::new(),
            read_limit: usize::MAX,
            write_limit: usize::MAX,
            fail_read: None,
            fail_after: None,
            on_write: None,
            probe: None,
        }
    }

    fn response(&self) -> (&str, &[u8]) {
        let end = self.output.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap() + 4;
        (std::str::from_utf8(&self.output[..end]).unwrap(), &self.output[end..])
    }
}

impl Read for Connection<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if let Some(error) = self.fail_read.take() {
            return Err(error.into());
        }
        let count = bytes.len().min(self.read_limit);
        self.input.read(&mut bytes[..count])
    }
}

impl Write for Connection<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(callback) = self.on_write.take() {
            callback();
        }
        let left = match self.fail_after {
            Some(limit) if self.output.len() >= limit => return Err(io::ErrorKind::BrokenPipe.into()),
            Some(limit) => limit - self.output.len(),
            None => usize::MAX,
        };
        let count = self.write_limit.min(bytes.len()).min(left);
        self.output.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl RequestStream for Connection<'_> {
    fn check_peer(&self) -> io::Result<()> {
        self.probe.as_ref().map_or(Ok(()), |check| check())
    }
}

struct Fixture {
    content: Cursor<Vec<u8>>,
    length: Option<u64>,
    modified: Option<SystemTime>,
    metadata_only: bool,

    truncate_on_seek: Option<usize>,
    seek_fails: bool,
    bytes_read: Option<Rc<Cell<usize>>>,
}

impl Fixture {
    fn new(bytes: &[u8]) -> Self {
        Self {
            content: Cursor::new(bytes.to_vec()),
            length: Some(bytes.len() as u64),
            modified: Some(UNIX_EPOCH + Duration::from_millis(1234)),
            metadata_only: false,

            truncate_on_seek: None,
            seek_fails: false,
            bytes_read: None,
        }
    }
}

impl Read for Fixture {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(!self.metadata_only, "更新时间查询不应读取正文");

        let count = self.content.read(buffer)?;
        if let Some(total) = &self.bytes_read {
            total.set(total.get() + count);
        }
        Ok(count)
    }
}

impl Seek for Fixture {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        assert!(!self.metadata_only);
        if self.seek_fails {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if let Some(length) = self.truncate_on_seek.take() {
            self.content.get_mut().truncate(length);
        }
        self.content.seek(position)
    }
}

impl PublishedFile for Fixture {
    fn length(&self) -> io::Result<u64> {
        assert!(!self.metadata_only);
        self.length.ok_or(io::ErrorKind::PermissionDenied.into())
    }

    fn modified(&self) -> io::Result<SystemTime> {
        self.modified.ok_or(io::ErrorKind::PermissionDenied.into())
    }

    fn version_tag(&self, _: u64) -> Option<String> {
        assert!(!self.metadata_only, "时间查询不应求取文件版本");
        None
    }
}

fn lookup(target: &str) -> Option<(String, bool)> {
    match crate::config::request_key(target)?.as_str() {
        "/report" => Some((PATH.into(), false)),
        "/report/updated-at" => Some((PATH.into(), true)),
        _ => None,
    }
}

fn call(request: &str, open: impl FnOnce(&str, bool) -> io::Result<Fixture>) -> Connection<'static> {
    let mut connection = Connection::new(request);
    serve_on(&mut connection, lookup, &AtomicBool::new(false), open);
    connection
}

fn status(connection: &Connection<'_>, code: u16) {
    let (headers, _) = connection.response();
    assert_eq!(&headers.as_bytes()[9..12], code.to_string().as_bytes(), "{headers}");
    assert!(headers.contains("Cache-Control: no-store\r\n"));
    assert!(headers.contains("Connection: close\r\n"));
    assert!(!headers.contains("private-dir"));
}

fn assert_header(connection: &Connection<'_>, name_value: &str) {
    assert!(connection.response().0.lines().any(|line| line == name_value), "{name_value}: {}", connection.response().0);
}

fn header<'a>(connection: &'a Connection<'_>, name: &str) -> &'a str {
    connection.response().0.lines().find_map(|line| line.strip_prefix(name)).unwrap()
}

fn must_not_open(_: &str, _: bool) -> io::Result<Fixture> {
    panic!("拒绝的请求不应打开文件")
}

#[test]
fn reads_one_request_with_safe_filename_and_head_uses_same_version() {
    let request = "GET /%72eport?ignored=/other HTTP/1.0\r\nHost: another-adapter\r\nContent-Length: 0\r\n\r\nDELETE /report HTTP/1.1\r\n\r\n";
    let mut get = Connection::new(request);
    get.read_limit = 3;
    get.write_limit = 5;
    get.fail_read = Some(io::ErrorKind::Interrupted);
    serve_on(&mut get, lookup, &AtomicBool::new(false), |path, metadata_only| {
        assert_eq!(path, PATH);
        assert!(!metadata_only);
        Ok(Fixture::new(b"abc"))
    });
    status(&get, 200);
    assert!(get.response().0.starts_with("HTTP/1.0 200"));
    assert_header(&get, "Content-Disposition: attachment; filename*=UTF-8''%E8%AE%B0%E5%BD%95%20final%25.bin");
    assert_header(&get, "Content-Length: 3");
    assert_header(&get, "Accept-Ranges: bytes");
    let etag = header(&get, "ETag: ");
    assert_eq!(etag, "\"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\"");
    assert_eq!(get.response().1, b"abc");

    let head = call("HEAD /report HTTP/1.1\r\nRange: bytes=1-1\r\n\r\n", |_, _| Ok(Fixture::new(b"abc")));
    status(&head, 200);
    assert_eq!(header(&head, "ETag: "), etag);
    assert_header(&head, "Content-Length: 3");
    assert_header(&head, "Accept-Ranges: bytes");
    assert!(head.response().1.is_empty());
    assert!(!head.response().0.contains("Content-Range:"));
}

#[test]
fn rejects_unpublished_invalid_oversized_and_mutating_requests_before_open() {
    for target in ["/", "/other", "/Report", "/report/", "/dir/../report", "/%2e%2e/report", "/report%2fupdated-at", "/report%5c", "/report%", "http://localhost/report"] {
        let connection = call(&format!("GET {target} HTTP/1.1\r\n\r\n"), must_not_open);
        status(&connection, 404);
        assert!(connection.response().1.is_empty());
    }
    for method in ["PUT", "POST", "DELETE", "anything"] {
        let connection = call(&format!("{method} /report HTTP/1.1\r\nContent-Length: 5\r\n\r\nsecret-data"), must_not_open);
        status(&connection, 405);
        assert_header(&connection, "Allow: GET, HEAD");
        assert!(connection.response().1.is_empty());
    }
    for headers in [
        "Transfer-Encoding: chunked\r\nContent-Length: 0\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Content-Length: 0\r\ncontent-length: 0\r\n",
        "Content-Length: 1\r\n",
        "Content-Length: 0, 0\r\n",
        "Content-Length: 18446744073709551616\r\n",
        "Content-Length: +0\r\n",
        "Invalid Header: test\r\n",
        "Host: example\nX-Test: abc\r\n",
    ] {
        let connection = call(&format!("GET /report HTTP/1.1\r\n{headers}\r\n"), must_not_open);
        status(&connection, 400);
        assert!(connection.response().1.is_empty());
    }
    let large = format!("GET /report HTTP/1.1\r\nX-Large: {}\r\n\r\n", "a".repeat(HEADER_LIMIT));
    status(&call(&large, must_not_open), 431);
    let many = format!("GET /report HTTP/1.1\r\n{}\r\n", "X-Test: 1\r\n".repeat(HEADER_COUNT + 1));
    status(&call(&many, must_not_open), 431);
    assert!(call("GET /report HTTP/1.1\r\n", must_not_open).output.is_empty());
}

#[test]
fn time_query_is_metadata_only_and_preserves_earlier_timestamps() {
    for (actual, expected) in [
        (UNIX_EPOCH + Duration::from_micros(1_234_999), &b"1234"[..]),
        (UNIX_EPOCH + Duration::from_millis(81), &b"81"[..]),
        (UNIX_EPOCH - Duration::from_micros(1), &b"-1"[..]),
    ] {
        let connection = call("GET /report/updated-at HTTP/1.1\r\nRange: bytes=1-1\r\n\r\n", |path, metadata_only| {
            assert_eq!(path, PATH);
            assert!(metadata_only);
            Ok(Fixture { metadata_only, modified: Some(actual), ..Fixture::new(b"not read") })
        });
        status(&connection, 200);
        assert_header(&connection, "Content-Type: text/plain");
        assert_header(&connection, &format!("Content-Length: {}", expected.len()));
        assert!(!connection.response().0.contains("ETag:"));
        assert_eq!(connection.response().1, expected);
    }
    let head = call("HEAD /report/updated-at HTTP/1.1\r\n\r\n", |_, metadata_only| {
        Ok(Fixture { metadata_only, ..Fixture::new(b"") })
    });
    status(&head, 200);
    assert_header(&head, "Content-Length: 4");
    assert!(head.response().1.is_empty());
}

#[test]
fn file_failures_reply_without_exposing_paths_and_recovery_needs_no_new_route() {
    for request in [GET, "GET /report/updated-at HTTP/1.1\r\n\r\n"] {
        for (error, code) in [(io::ErrorKind::NotFound, 404), (io::ErrorKind::PermissionDenied, 503), (io::ErrorKind::IsADirectory, 503)] {
            let failed = call(request, |_, _| Err(io::Error::new(error, PATH)));
            status(&failed, code);
            assert!(failed.response().1.is_empty());
        }
        let available = call(request, |_, metadata_only| Ok(Fixture { metadata_only, ..Fixture::new(b"recovered") }));
        status(&available, 200);
    }
    let metadata = call("GET /report/updated-at HTTP/1.1\r\n\r\n", |_, metadata_only| {
        Ok(Fixture { metadata_only, modified: None, ..Fixture::new(b"") })
    });
    status(&metadata, 503);
    for fixture in [
        Fixture { length: None, ..Fixture::new(b"abc") },
        Fixture { length: Some(4), ..Fixture::new(b"abc") },
        Fixture { seek_fails: true, ..Fixture::new(b"abc") },
    ] {
        let failed = call(GET, |_, _| Ok(fixture));
        status(&failed, 503);
        assert!(failed.response().1.is_empty());
    }
}

#[test]
fn single_ranges_and_large_decimal_fields_obey_content_length_and_bounds() {
    let request = |range: &str| format!("GET /report HTTP/1.1\r\nRange: {range}\r\n\r\n");
    for (range, interval, body) in [
        ("bytes=1-3", "1-3", &b"bcd"[..]),
        ("ByTeS=4-", "4-5", &b"ef"[..]),
        ("bytes=-2", "4-5", &b"ef"[..]),
        ("bytes=3-18446744073709551616", "3-5", &b"def"[..]),
        ("bytes=-18446744073709551616000", "0-5", &b"abcdef"[..]),
    ] {
        let connection = call(&request(range), |_, _| Ok(Fixture::new(b"abcdef")));
        status(&connection, 206);
        assert_header(&connection, &format!("Content-Range: bytes {interval}/6"));
        assert_header(&connection, &format!("Content-Length: {}", body.len()));
        assert_eq!(connection.response().1, body);
    }
    for range in ["bytes=6-", "bytes=18446744073709551616-", "bytes=-0", "bytes=3-2", "bytes=2-ab", "bytes=12"] {
        let connection = call(&request(range), |_, _| Ok(Fixture::new(b"abcdef")));
        status(&connection, 416);
        assert_header(&connection, "Content-Range: bytes */6");
        assert_header(&connection, "Content-Length: 0");
        assert!(connection.response().1.is_empty());
    }
    let empty = call(&request("bytes=0-"), |_, _| Ok(Fixture::new(b"")));
    status(&empty, 416);
    assert_header(&empty, "Content-Range: bytes */0");
    let empty = call(GET, |_, _| Ok(Fixture::new(b"")));
    status(&empty, 200);
    assert_header(&empty, "Content-Length: 0");
    assert!(empty.response().1.is_empty());
    for range in ["items=0-2", "garbage", "bytes=0-1,4-5", "bytes=0-1\r\nRange: bytes=4-5"] {
        let connection = call(&request(range), |_, _| Ok(Fixture::new(b"abcdef")));
        status(&connection, 200);
        assert_eq!(connection.response().1, b"abcdef");
        assert!(!connection.response().0.contains("Content-Range:"));
    }
}

#[test]
fn if_range_honors_only_exact_strong_tag_even_if_modified_time_and_size_match() {
    let old = call(GET, |_, _| Ok(Fixture::new(b"abcdef")));
    let etag = header(&old, "ETag: ");
    let load = |validator: &str, bytes: &[u8]| {
        let request = format!("GET /report HTTP/1.1\r\nRange: bytes=3-\r\nIf-Range: {validator}\r\n\r\n");
        call(&request, |_, _| Ok(Fixture::new(bytes)))
    };
    let matching = load(etag, b"abcdef");
    status(&matching, 206);
    assert_eq!(matching.response().1, b"def");
    let replaced = load(etag, b"ABCDEF");
    status(&replaced, 200);
    assert_ne!(header(&replaced, "ETag: "), etag);
    assert_eq!(replaced.response().1, b"ABCDEF");
    for invalid in [format!("W/{etag}"), "Sat, 01 Jan 2000 00:00:00 GMT".into(), format!("{etag}\r\nIf-Range: {etag}")] {
        let response = load(&invalid, b"abcdef");
        status(&response, 200);
        assert_eq!(response.response().1, b"abcdef");
    }
    let response = call("GET /report HTTP/1.1\r\nRange: bytes=99-\r\nIf-Range: \"old\"\r\n\r\n", |_, _| Ok(Fixture::new(b"abc")));
    status(&response, 200);
    assert_eq!(response.response().1, b"abc");
}

struct LargeFile {
    offset: u64,
    max_read: usize,
    remaining: usize,
}

impl Read for LargeFile {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.max_read = self.max_read.max(bytes.len());
        // 若错误地返回整份文件，仍只读取少量夹具数据。
        let count = bytes.len().min(self.remaining);
        self.remaining -= count;
        for byte in &mut bytes[..count] {
            // 内容编码高位位置，截断到 u32 后输出不同。
            *byte = (self.offset >> 32) as u8 ^ self.offset as u8;
            self.offset += 1;
        }
        Ok(count)
    }
}

impl Seek for LargeFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let SeekFrom::Start(offset) = position else { panic!("需要绝对文件偏移") };
        self.offset = offset;
        Ok(offset)
    }
}

impl PublishedFile for &mut LargeFile {
    fn length(&self) -> io::Result<u64> {
        Ok(4_295_229_440)
    }

    fn modified(&self) -> io::Result<SystemTime> {
        Ok(UNIX_EPOCH)
    }

    fn version_tag(&self, _: u64) -> Option<String> {
        Some("\"snapshot\"".into())
    }
}

#[test]
fn large_range_seeks_past_four_gib_and_limits_reads_and_payload() {
    let mut file = LargeFile {
        offset: 0,
        max_read: 0,
        remaining: 131_073,
    };
    let mut connection = Connection::new(concat!(
        "GET /report HTTP/1.1\r\n",
        "Range: bytes=4294967296-4295098368\r\n",
        "If-Range: \"snapshot\"\r\n\r\n",
    ));
    let published = &mut file;
    serve_on(&mut connection, lookup, &AtomicBool::new(false), move |_, _| {
        Ok(published)
    });
    status(&connection, 206);
    assert_header(&connection, "Content-Length: 131073");
    assert_header(&connection, "Content-Range: bytes 4294967296-4295098368/4295229440");
    let body = connection.response().1;
    assert_eq!(body.len(), 131_073);
    assert_eq!(&body[..4], &[1, 0, 3, 2]);
    assert_eq!(body[131_072], 1);
    assert_eq!(file.max_read, CHUNK);
    assert_eq!(file.offset, 4_295_098_369);
}

#[test]
fn copied_links_follow_manual_replacement_without_resuming_old_bytes() -> io::Result<()> {
    use crate::{config, Config, Item};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("原始报告.txt");
    let cfg = Config {
        items: vec![Item {
            ip: "192.168.1.20".into(),
            path: "/公共 资料/report".into(),
            file: path.to_str().unwrap().to_owned(),
        }],
        ..Config::default()
    };
    let (download, updated) = cfg.urls(0).unwrap();
    let routes = config::routes(&cfg).unwrap();
    let get = |url: &str, extra: &str| {
        let target = url.strip_prefix("http://192.168.1.20:47863").unwrap();
        let mut stream = Connection::new(&format!("GET {target} HTTP/1.1\r\nHost: 10.10.10.20:47863\r\n{extra}\r\n"));
        serve(&mut stream, |raw| {
            let &(index, time) = routes.get(&config::request_key(raw)?)?;
            Some((cfg.items[index].file.clone(), time))
        }, &AtomicBool::new(false));
        stream
    };
    status(&get(&updated, ""), 404);
    std::fs::write(&path, b"before")?;
    {
        let _writer = File::options().write(true).open(&path)?;
        status(&get(&download, ""), 503);
        status(&get(&updated, ""), 503);
    }
    let first = get(&download, "");
    let etag = header(&first, "ETag: ");
    let resume = format!("Range: bytes=3-\r\nIf-Range: {etag}\r\n");
    let partial = get(&download, &resume);
    status(&partial, 206);
    assert_header(&partial, "Content-Range: bytes 3-5/6");
    assert_eq!(partial.response().1, b"ore");
    let modified = path.metadata()?.modified()?;
    // 保留旧文件身份，避免文件系统回收 ID 后测试依赖时间精度区分两份内容。
    std::fs::rename(&path, dir.path().join("retired.txt"))?;
    std::fs::write(&path, b"latest")?;
    File::options().write(true).open(&path)?.set_modified(modified)?;
    let replacement = get(&download, &resume);
    status(&replacement, 200);
    assert_ne!(header(&replacement, "ETag: "), etag);
    assert_eq!(replacement.response().1, b"latest");
    assert_eq!(get(&updated, "").response().1, modified.duration_since(UNIX_EPOCH).unwrap().as_millis().to_string().as_bytes());
    Ok(())
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn diagnoses_outcomes_and_exact_partial_bytes_without_protocol_secrets() {
    let logs = Logs::default();
    let output = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || output.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let request = "GET /report?token=UNIQUE_QUERY HTTP/1.1\r\nAuthorization: Bearer UNIQUE_AUTH\r\n\r\n";
        let payload = b"UNIQUE_CONTENT";
        let success = call(request, |_, _| Ok(Fixture::new(payload)));
        let header_bytes = success.response().0.len();
        assert_eq!(success.response().1, payload);
        let rejected = call("POST /report HTTP/1.1\r\n\r\nUNIQUE_INCOMING_PAYLOAD", must_not_open);
        status(&rejected, 405);
        let mut interrupted = Connection::new(request);
        interrupted.fail_after = Some(header_bytes + 3);
        serve_on(&mut interrupted, lookup, &AtomicBool::new(false), |_, _| Ok(Fixture::new(payload)));
        assert_eq!(interrupted.response().1, b"UNI");
        let short = call(GET, |_, _| Ok(Fixture { truncate_on_seek: Some(4), ..Fixture::new(payload) }));
        assert_eq!(short.response().1, b"UNIQ");
        assert_header(&short, "Content-Length: 14");

        let cancel = AtomicBool::new(false);
        let mut cancelled = Connection::new(GET);
        cancelled.on_write = Some(Box::new(|| cancel.store(true, Ordering::Relaxed)));
        serve_on(&mut cancelled, lookup, &cancel, |_, _| Ok(Fixture::new(payload)));
        status(&cancelled, 200);
        assert!(cancelled.response().1.is_empty());

        let unavailable = call(GET, |_, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "UNIQUE_ERROR_TEXT")));
        status(&unavailable, 503);
    });
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    for (event, facts) in [
        ("file_server_file_opening", &["private-dir", "metadata_only=false"][..]),
        ("file_server_request_started", &["direction=\"inbound\"", "attempt=1"][..]),
        ("file_server_response_started", &["status=200", "content_length=14"][..]),
        ("file_server_request_finished", &["response_complete=true", "bytes_sent=14"][..]),
        ("file_server_request_rejected", &["method_not_allowed", "status=405"][..]),
        ("file_server_request_interrupted", &["response_body", "BrokenPipe", "bytes_sent=3", "response_complete=false"][..]),
        ("file_server_request_interrupted", &["file_read", "UnexpectedEof", "bytes_sent=4", "response_complete=false"][..]),
        ("file_server_request_cancelled", &["file_read", "bytes_sent=0", "response_complete=false"][..]),
        ("file_server_file_unavailable", &["file_open", "PermissionDenied", "status=503"][..]),
    ] {
        assert!(text.lines().any(|line| line.contains(event) && facts.iter().all(|fact| line.contains(fact))), "{event} {facts:?}: {text}");
    }
    for secret in ["UNIQUE_QUERY", "UNIQUE_AUTH", "UNIQUE_CONTENT", "UNIQUE_INCOMING_PAYLOAD", "UNIQUE_ERROR_TEXT"] {
        assert!(!text.contains(secret));
    }
}

#[test]
fn disconnected_client_does_not_hash_the_rest_or_send_a_response() {
    let bytes = vec![9; CHUNK * 3];
    let bytes_read = Rc::new(Cell::new(0));
    let mut interrupted = Connection::new(GET);
    interrupted.probe = Some(Box::new(|| {
        if bytes_read.get() >= CHUNK {
            Err(io::ErrorKind::ConnectionReset.into())
        } else {
            Ok(())
        }
    }));
    serve_on(&mut interrupted, lookup, &AtomicBool::new(false), |_, _| {
        Ok(Fixture { bytes_read: Some(Rc::clone(&bytes_read)), ..Fixture::new(&bytes) })
    });
    assert_eq!(bytes_read.get(), CHUNK);
    assert!(interrupted.output.is_empty());

    let independent_client = call(GET, |_, _| Ok(Fixture::new(b"still available")));
    status(&independent_client, 200);
    assert_eq!(independent_client.response().1, b"still available");
}

#[test]
fn honors_header_deadline_inactivity_and_cancel_without_reading_published_file() {
    let cancel = AtomicBool::new(false);
    let mut connection = Connection::new(GET);
    let error = read_head(&mut connection, &mut [0; HEADER_LIMIT], &cancel, Instant::now()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(connection.input.position(), 0);
    connection.fail_read = Some(io::ErrorKind::TimedOut);
    serve_on(&mut connection, lookup, &cancel, must_not_open);
    status(&connection, 408);
    let mut cancelled = Connection::new(GET);
    cancel.store(true, Ordering::Relaxed);
    serve_on(&mut cancelled, lookup, &cancel, must_not_open);
    assert_eq!(cancelled.input.position(), 0);
    assert!(cancelled.output.is_empty());
}
