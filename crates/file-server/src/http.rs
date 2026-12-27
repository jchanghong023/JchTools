use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jchtools_foundation::logging;
use sha2::{Digest, Sha256};

pub(crate) const HEADER_LIMIT: usize = 8 * 1024;
const HEADER_COUNT: usize = 32;
const HEADER_TIME: Duration = Duration::from_secs(10);
const CHUNK: usize = 64 * 1024;
const COMPONENT: &str = "file_server";

pub(crate) trait RequestStream: Read + Write {
    fn check_peer(&self) -> io::Result<()>;
}

pub(crate) fn serve(
    stream: &mut impl RequestStream,
    lookup: impl FnOnce(&str) -> Option<(String, bool)>,
    cancel: &AtomicBool,
) {
    serve_on(stream, lookup, cancel, |path, _| crate::files::open(path));
}

fn serve_on<F: PublishedFile>(
    stream: &mut impl RequestStream,
    lookup: impl FnOnce(&str) -> Option<(String, bool)>,
    cancel: &AtomicBool,
    open: impl FnOnce(&str, bool) -> io::Result<F>,
) {
    let started = Instant::now();
    tracing::info!(component = COMPONENT, event = "file_server_request_started", direction = "inbound", attempt = 1, header_deadline_ms = HEADER_TIME.as_millis() as u64, "开始接收 HTTP 请求");
    let mut response = Response {
        stream,
        cancel,
        version: 1,
        stage: "request_head",
        status: None,
        head_sent: false,
        bytes_sent: 0,
    };
    let result = handle_request(&mut response, lookup, open, started + HEADER_TIME);
    let elapsed_ms = logging::elapsed_ms(started);
    match result {
        Ok(()) => tracing::info!(component = COMPONENT, event = "file_server_request_finished", stage = response.stage, status = response.status, response_complete = true, bytes_sent = response.bytes_sent, elapsed_ms, decision = "close", "HTTP 响应发送完毕"),
        Err(error) if error.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
            tracing::info!(component = COMPONENT, event = "file_server_request_cancelled", stage = response.stage, status = response.status.filter(|_| response.head_sent), response_complete = false, bytes_sent = response.bytes_sent, elapsed_ms, decision = "close", "已取消 HTTP 请求");
        }
        Err(error) => tracing::error!(component = COMPONENT, event = "file_server_request_interrupted", stage = response.stage, status = response.status.filter(|_| response.head_sent), response_complete = false, bytes_sent = response.bytes_sent, error_type = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms, decision = "close", "HTTP 请求未完成"),
    }
}

fn handle_request<F: PublishedFile>(
    response: &mut Response<'_, impl RequestStream>,
    lookup: impl FnOnce(&str) -> Option<(String, bool)>,
    open: impl FnOnce(&str, bool) -> io::Result<F>,
    deadline: Instant,
) -> io::Result<()> {
    let mut bytes = [0; HEADER_LIMIT];
    let end = match read_head(response.stream, &mut bytes, response.cancel, deadline) {
        Ok(Some(end)) => end,
        Ok(None) => return response.reject(431, "header_bytes"),
        Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
            tracing::warn!(component = COMPONENT, event = "file_server_header_timeout", stage = "request_head", error_type = ?error.kind(), error_code = error.raw_os_error(), "HTTP 请求头读取超时");
            return response.reject(408, "header_timeout");
        }
        Err(error) => return Err(error),
    };
    if bytes[..end].iter().enumerate().any(|(i, &byte)| {
        byte == b'\n' && (i == 0 || bytes[i - 1] != b'\r')
    }) {
        return response.reject(400, "invalid_line_ending");
    }
    let mut slots = [httparse::EMPTY_HEADER; HEADER_COUNT];
    let mut request = httparse::Request::new(&mut slots);
    match request.parse(&bytes[..end]) {
        Ok(httparse::Status::Complete(parsed)) if parsed == end => {}
        Err(httparse::Error::TooManyHeaders) => return response.reject(431, "header_count"),
        _ => return response.reject(400, "invalid_header"),
    }
    let (Some(method), Some(target), Some(version @ (0 | 1))) = (request.method, request.path, request.version) else {
        return response.reject(400, "invalid_request_line");
    };
    response.version = version;
    let logged_method = match method {
        "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" | "TRACE" | "CONNECT" => method,
        _ => "other",
    };
    tracing::debug!(component = COMPONENT, event = "file_server_request_parsed", method = logged_method, protocol = if version == 1 { "HTTP/1.1" } else { "HTTP/1.0" }, headers = request.headers.len(), "已解析 HTTP 请求头");
    let Some(headers) = RequestHeaders::parse(request.headers) else {
        return response.reject(400, "ambiguous_framing");
    };
    let head = method == "HEAD";
    if !head && method != "GET" {
        return response.reject(405, "method_not_allowed");
    }
    if headers.has_body {
        return response.reject(400, "unexpected_body");
    }
    check_cancel(response.cancel)?;
    let Some((path, metadata_only)) = lookup(target) else {
        return response.reject(404, "unpublished_route");
    };
    tracing::debug!(component = COMPONENT, event = "file_server_file_opening", local_path = %path, metadata_only, "打开已发布的本地文件");
    let mut file = match open(&path, metadata_only) {
        Ok(file) => file,
        Err(error) => return response.file_error("file_open", &error),
    };
    if metadata_only {
        let modified = match file.modified() {
            Ok(modified) => modified,
            Err(error) => return response.file_error("file_modified", &error),
        };
        let millis = match modified.duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_millis() as i128,
            Err(before) => -((before.duration().as_nanos().div_ceil(1_000_000)) as i128),
        };
        let body = millis.to_string();
        response.send_head(200, body.len() as u64, "Content-Type: text/plain\r\n")?;
        return if head { Ok(()) } else { response.send_body(body.as_bytes()) };
    }
    download(response, &mut file, &path, head, headers)
}

fn read_head(
    stream: &mut impl Read,
    bytes: &mut [u8],
    cancel: &AtomicBool,
    deadline: Instant,
) -> io::Result<Option<usize>> {
    let mut filled: usize = 0;
    while filled < bytes.len() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        check_cancel(cancel)?;
        let count = match stream.read(&mut bytes[filled..]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let from = filled.saturating_sub(3);
        filled += count;
        if let Some(index) = bytes[from..filled].windows(4).position(|window| window == b"\r\n\r\n") {
            return Ok(Some(from + index + 4));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct RequestHeaders<'a> {
    has_body: bool,
    range: Option<&'a [u8]>,
    if_range: Option<&'a [u8]>,
}

impl<'a> RequestHeaders<'a> {
    fn parse(headers: &[httparse::Header<'a>]) -> Option<Self> {
        let mut result = Self::default();
        let mut saw_length = false;
        for header in headers {
            if header.name.eq_ignore_ascii_case("transfer-encoding") {
                return None;
            }
            if header.name.eq_ignore_ascii_case("content-length") {
                if saw_length || !digits(header.value) {
                    return None;
                }
                let length = std::str::from_utf8(header.value).ok()?.parse::<u64>().ok()?;
                saw_length = true;
                result.has_body = length != 0;
            } else if header.name.eq_ignore_ascii_case("range") {
                // 多个 Range 字段等价于多个范围，不尝试合并或发 multipart。
                result.range = Some(if result.range.is_some() { b"," } else { header.value });
            } else if header.name.eq_ignore_ascii_case("if-range") {
                result.if_range = Some(if result.if_range.is_some() { b"" } else { header.value });
            }
        }
        Some(result)
    }
}

trait PublishedFile: Read + Seek {
    fn length(&self) -> io::Result<u64>;
    fn modified(&self) -> io::Result<SystemTime>;
    fn version_tag(&self, length: u64) -> Option<String>;
}

impl PublishedFile for File {
    fn length(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn modified(&self) -> io::Result<SystemTime> {
        self.metadata()?.modified()
    }

    fn version_tag(&self, length: u64) -> Option<String> {
        crate::version::etag(self, length)
    }
}

fn download(
    response: &mut Response<'_, impl RequestStream>,
    file: &mut impl PublishedFile,
    path: &str,
    head: bool,
    headers: RequestHeaders<'_>,
) -> io::Result<()> {
    let length = match file.length() {
        Ok(length) => length,
        Err(error) => return response.file_error("file_length", &error),
    };
    let mut buffer = None;
    response.stage = "file_version";
    check_cancel(response.cancel)?;
    let (etag, source) = if let Some(etag) = file.version_tag(length) {
        (etag, "file_change_id")
    } else {
        response.stage = "file_hash";
        let Some(etag) = strong_etag(response, file, length, buffer.get_or_insert_with(|| [0; CHUNK]))? else {
            return Ok(());
        };
        (etag, "sha256")
    };
    tracing::debug!(component = COMPONENT, event = "file_server_version_identified", source, file_length = length, "已取得强文件版本标识");
    respond_download(response, Snapshot { file, length, etag: &etag }, path, head, headers, &mut buffer)
}

struct Snapshot<'a, F> {
    file: &'a mut F,
    length: u64,
    etag: &'a str,
}

fn respond_download(
    response: &mut Response<'_, impl Write>,
    snapshot: Snapshot<'_, impl Read + Seek>,
    path: &str,
    head: bool,
    headers: RequestHeaders<'_>,
    buffer: &mut Option<[u8; CHUNK]>,
) -> io::Result<()> {
    let Snapshot { file, length, etag } = snapshot;
    let selection = select(head, &headers, etag.as_bytes(), length);
    let version_check = match headers.if_range {
        _ if head || headers.range.is_none() => "not_applicable",
        None => "not_requested",
        Some(value) if value == etag.as_bytes() => "matched",
        Some(value) if value.starts_with(b"W/") => "weak",
        Some(value) if value.starts_with(b"\"") && value.ends_with(b"\"") => "mismatch",
        Some(_) => "unconfirmed",
    };
    tracing::debug!(component = COMPONENT, event = "file_server_range_evaluated", decision = selection.reason(), version_check, file_length = length, "已决定文件版本及范围处理方式");
    let mut extra = format!("Accept-Ranges: bytes\r\nETag: {etag}\r\n");
    let (status, start, count) = match selection {
        Selection::Full(_) => (200, 0, length),
        Selection::Partial(start, end) => {
            tracing::debug!(component = COMPONENT, event = "file_server_range_selected", range_start = start, range_end = end, "采用请求的字节范围");
            let _ = write!(extra, "Content-Range: bytes {start}-{end}/{length}\r\n");
            (206, start, end - start + 1)
        }
        Selection::Unsatisfiable => {
            let _ = write!(extra, "Content-Range: bytes */{length}\r\n");
            return response.send_head(416, 0, &extra);
        }
    };
    extra.push_str("Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename*=UTF-8''");
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    encode_filename(&mut extra, name);
    extra.push_str("\r\n");
    if !head && count != 0 {
        check_cancel(response.cancel)?;
        if let Err(error) = file.seek(SeekFrom::Start(start)) {
            return response.file_error("file_seek", &error);
        }
    }
    response.send_head(status, count, &extra)?;
    if !head && count != 0 {
        send_file(response, file, buffer.get_or_insert_with(|| [0; CHUNK]), count)?;
    }
    Ok(())
}

fn encode_filename(output: &mut String, name: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[(byte >> 4) as usize]));
            output.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
    }
}

fn strong_etag(
    response: &mut Response<'_, impl RequestStream>,
    file: &mut impl Read,
    mut length: u64,
    buffer: &mut [u8],
) -> io::Result<Option<String>> {
    let mut digest = Sha256::new();
    while length != 0 {
        check_cancel(response.cancel)?;
        response.stream.check_peer()?;
        let bytes = match file_chunk(file, buffer, length, response.cancel) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                response.file_error("file_hash", &error)?;
                return Ok(None);
            }
        };
        digest.update(bytes);
        length -= bytes.len() as u64;
    }
    Ok(Some(format!("\"{}\"", hex::encode(digest.finalize()))))
}

fn send_file(
    response: &mut Response<'_, impl Write>,
    file: &mut impl Read,
    buffer: &mut [u8],
    mut remaining: u64,
) -> io::Result<()> {
    while remaining != 0 {
        response.stage = "file_read";
        let bytes = file_chunk(file, buffer, remaining, response.cancel)?;
        response.send_body(bytes)?;
        remaining -= bytes.len() as u64;
    }
    Ok(())
}

fn file_chunk<'a>(
    file: &mut impl Read,
    buffer: &'a mut [u8],
    remaining: u64,
    cancel: &AtomicBool,
) -> io::Result<&'a [u8]> {
    let count = remaining.min(buffer.len() as u64) as usize;
    let read = read_chunk(file, &mut buffer[..count], cancel)?;
    if read == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(&buffer[..read])
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn read_chunk(read: &mut impl Read, bytes: &mut [u8], cancel: &AtomicBool) -> io::Result<usize> {
    loop {
        check_cancel(cancel)?;
        match read.read(bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Selection {
    Full(&'static str),
    Partial(u64, u64),
    Unsatisfiable,
}

impl Selection {
    fn reason(&self) -> &'static str {
        match *self {
            Self::Full(reason) => reason,
            Self::Partial(..) => "single_range",
            Self::Unsatisfiable => "unsatisfiable",
        }
    }
}

fn select(head: bool, headers: &RequestHeaders<'_>, etag: &[u8], length: u64) -> Selection {
    if head {
        return Selection::Full("head");
    }
    let Some(range) = headers.range else {
        return Selection::Full("no_range");
    };
    if headers.if_range.is_some_and(|value| value != etag) {
        return Selection::Full("if_range_unconfirmed");
    }
    if range.contains(&b',') {
        return Selection::Full("multiple_ranges");
    }
    let Some((unit, spec)) = split_at_byte(range, b'=') else {
        return Selection::Full("unknown_range_unit");
    };
    if !unit.eq_ignore_ascii_case(b"bytes") {
        return Selection::Full("unknown_range_unit");
    }
    match byte_range(spec, length) {
        Some((start, end)) => Selection::Partial(start, end),
        None => Selection::Unsatisfiable,
    }
}

fn byte_range(spec: &[u8], length: u64) -> Option<(u64, u64)> {
    let last = length.checked_sub(1)?;
    let (start, end) = split_at_byte(spec, b'-')?;
    if start.is_empty() {
        let suffix = range_number(end)?;
        return (suffix != 0).then(|| (length.saturating_sub(suffix), last));
    }
    let start = range_number(start)?;
    let end = if end.is_empty() { last } else { range_number(end)?.min(last) };
    (start <= end).then_some((start, end))
}

fn split_at_byte(value: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let index = value.iter().position(|&value| value == byte)?;
    Some((&value[..index], &value[index + 1..]))
}

fn digits(number: &[u8]) -> bool {
    !number.is_empty() && number.iter().all(u8::is_ascii_digit)
}

fn range_number(number: &[u8]) -> Option<u64> {
    // 超过 u64 的十进制值仍有明确含义：不能作为起点，但可覆盖整个余段。
    number.split_first()?;
    number.iter().try_fold(0_u64, |value, &digit| {
        digit.is_ascii_digit().then(|| value.saturating_mul(10).saturating_add(u64::from(digit - b'0')))
    })
}

struct Response<'a, S> {
    stream: &'a mut S,
    cancel: &'a AtomicBool,
    version: u8,
    stage: &'static str,
    status: Option<u16>,
    head_sent: bool,
    bytes_sent: u64,
}

impl<S: Write> Response<'_, S> {
    fn reject(&mut self, status: u16, reason: &'static str) -> io::Result<()> {
        tracing::warn!(component = COMPONENT, event = "file_server_request_rejected", stage = self.stage, status, reason, decision = "reply_and_close", "已拒绝 HTTP 请求");
        self.send_head(status, 0, if status == 405 { "Allow: GET, HEAD\r\n" } else { "" })
    }

    fn file_error(&mut self, stage: &'static str, error: &io::Error) -> io::Result<()> {
        let status = if error.kind() == io::ErrorKind::NotFound { 404 } else { 503 };
        macro_rules! log_file_error {
            ($level:expr) => {
                tracing::event!($level, component = COMPONENT, event = "file_server_file_unavailable", stage, status, error_type = ?error.kind(), error_code = error.raw_os_error(), decision = "reply_and_close", "无法读取已发布文件")
            };
        }
        if status == 404 {
            log_file_error!(tracing::Level::INFO);
        } else {
            log_file_error!(tracing::Level::ERROR);
        }
        self.send_head(status, 0, "")
    }

    fn send_head(&mut self, status: u16, length: u64, extra: &str) -> io::Result<()> {
        self.stage = "response_head";
        self.status = Some(status);
        let reason = match status {
            200 => "OK",
            206 => "Partial Content",
            400 => "Bad Request",
            404 => "Not Found",
            405 => "Method Not Allowed",
            408 => "Request Timeout",
            416 => "Range Not Satisfiable",
            431 => "Request Header Fields Too Large",
            503 => "Service Unavailable",
            _ => unreachable!("未定义的 HTTP 状态"),
        };
        let version = self.version;
        let head = format!("HTTP/1.{version} {status} {reason}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Length: {length}\r\n{extra}\r\n");
        self.send(head.as_bytes(), false)?;
        self.head_sent = true;
        tracing::debug!(component = COMPONENT, event = "file_server_response_started", stage = self.stage, status, content_length = length, "已发送 HTTP 响应头");
        Ok(())
    }

    fn send_body(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stage = "response_body";
        self.send(bytes, true)
    }

    fn send(&mut self, mut bytes: &[u8], body: bool) -> io::Result<()> {
        while !bytes.is_empty() {
            check_cancel(self.cancel)?;
            match self.stream.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    if body {
                        self.bytes_sent += written as u64;
                    }
                    bytes = &bytes[written..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
