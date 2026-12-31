use std::cell::Cell;
use std::io::{self, BufRead, Read, Write};
use std::time::{Duration, Instant};

use super::Fault;
use super::super::InputLimit;

#[cfg(test)]
mod tests;

const HEADER_LIMIT: usize = 32 * 1024;
const ERROR_LIMIT: usize = 16 * 1024;
const ERROR_READ_LIMIT: Duration = Duration::from_secs(1);
const REJECTION_DELIVERY_RESERVE: Duration = Duration::from_secs(1);
pub(super) const EVENT_LIMIT: usize = 8 * 1024 * 1024;
pub(super) const EVENT_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) struct Time<'a> {
    deadline: Instant,
    event: Cell<Instant>,
    cancel: &'a dyn Fn() -> bool,
}

impl<'a> Time<'a> {
    pub(super) fn new(deadline: Instant, cancel: &'a dyn Fn() -> bool, now: Instant) -> Self {
        Self {
            deadline,
            event: Cell::new(now + EVENT_TIMEOUT),
            cancel,
        }
    }

    pub(super) fn remaining(&self) -> Result<Duration, Fault> {
        self.check()?;
        Ok(self
            .deadline
            .min(self.event.get())
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1)))
    }

    pub(super) fn check(&self) -> Result<(), Fault> {
        let now = Instant::now();
        if (self.cancel)() {
            Err(Fault::Cancelled)
        } else if now >= self.deadline {
            Err(Fault::Deadline)
        } else if now >= self.event.get() {
            Err(Fault::Timeout)
        } else {
            Ok(())
        }
    }

    pub(super) fn set_event_deadline(&self, deadline: Instant) {
        self.event.set(deadline);
    }

    pub(super) fn io_fault(&self, err: &io::Error) -> Fault {
        self.check().err().unwrap_or_else(|| match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Fault::Timeout,
            _ => Fault::Broken,
        })
    }
}

pub(super) struct Bounded<'a, 'b, T>(pub(super) T, pub(super) &'a Time<'b>);

impl<T> Bounded<'_, '_, T> {
    fn io<R>(&mut self, mut op: impl FnMut(&mut T) -> io::Result<R>) -> io::Result<R> {
        loop {
            self.1.check().map_err(|_| io::ErrorKind::TimedOut)?;
            match op(&mut self.0) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                    ) => {}
                result => return result,
            }
        }
    }
}

impl<T: Read> Read for Bounded<'_, '_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.io(|socket| socket.read(bytes))
    }
}

impl<T: Write> Write for Bounded<'_, '_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.io(|socket| socket.write(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.io(Write::flush)
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn eof() -> io::Error {
    io::ErrorKind::UnexpectedEof.into()
}

fn line(reader: &mut impl BufRead, out: &mut Vec<u8>, limit: usize) -> io::Result<()> {
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Err(eof());
        }
        let newline = bytes.iter().position(|b| *b == b'\n');
        let len = newline.map_or(bytes.len(), |i| i + 1);
        if len > limit.saturating_sub(out.len()) {
            return Err(invalid());
        }
        out.extend_from_slice(&bytes[..len]);
        reader.consume(len);
        if newline.is_some() {
            return Ok(());
        }
    }
}

#[derive(Clone, Copy)]
enum Framing {
    Close,
    Length(u64),
    Chunked(u64, bool),
    End,
}

struct Body<R> {
    inner: R,
    framing: Framing,
    chunk_header: Vec<u8>,
}

impl<R: BufRead> Body<R> {
    fn chunk_size(&mut self, needs_crlf: bool) -> io::Result<u64> {
        if needs_crlf {
            let mut end = [0; 2];
            self.inner.read_exact(&mut end)?;
            if end != *b"\r\n" {
                return Err(invalid());
            }
        }
        self.chunk_header.clear();
        line(&mut self.inner, &mut self.chunk_header, HEADER_LIMIT)?;
        let end = self
            .chunk_header
            .strip_suffix(b"\r\n")
            .ok_or_else(invalid)?;
        let size = end.split(|b| *b == b';').next().ok_or_else(invalid)?;
        if size.is_empty() || !size.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid());
        }
        u64::from_str_radix(str::from_utf8(size).map_err(|_| invalid())?, 16).map_err(|_| invalid())
    }
}

impl<R: BufRead> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let left = match self.framing {
            Framing::Close => return self.inner.read(buf),
            Framing::End | Framing::Length(0) => return Ok(0),
            Framing::Chunked(0, needs_crlf) => {
                let size = self.chunk_size(needs_crlf)?;
                if size == 0 {
                    // 尾部字段与模型协议无关；响应连接不会重用。
                    self.framing = Framing::End;
                    return Ok(0);
                }
                self.framing = Framing::Chunked(size, true);
                size
            }
            Framing::Chunked(left, _) | Framing::Length(left) => left,
        };
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buf[..len])?;
        if read == 0 {
            return Err(eof());
        }
        let left = left - read as u64;
        self.framing = match self.framing {
            Framing::Chunked(..) => Framing::Chunked(left, true),
            _ => Framing::Length(left),
        };
        Ok(read)
    }
}

pub(super) fn header<'a>(
    headers: &[httparse::Header<'a>],
    name: &str,
) -> Result<Option<&'a str>, Fault> {
    let mut values = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = values
        .next()
        .map(|h| str::from_utf8(h.value).map(str::trim))
        .transpose()
        .map_err(|_| Fault::Broken)?;
    if values.next().is_some() {
        return Err(Fault::Broken);
    }
    Ok(value)
}

fn framing(headers: &[httparse::Header<'_>]) -> Result<Framing, Fault> {
    match (
        header(headers, "Transfer-Encoding")?,
        header(headers, "Content-Length")?,
    ) {
        (Some(te), None) if te.eq_ignore_ascii_case("chunked") => Ok(Framing::Chunked(0, false)),
        (None, Some(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().map(Framing::Length).map_err(|_| Fault::Broken)
        }
        (None, None) => Ok(Framing::Close),
        _ => Err(Fault::Broken),
    }
}

fn from_date(unix: i64) -> Option<u64> {
    u64::try_from(unix.saturating_sub(chrono::Utc::now().timestamp()).max(0)).ok()
}

pub(super) fn retry_after(raw: &str) -> Option<u64> {
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw.parse().ok();
    }
    from_date(chrono::DateTime::parse_from_rfc2822(raw).ok()?.timestamp())
}

pub(super) fn model_missing(error: &serde_json::Value) -> bool {
    error["code"].as_str() == Some("model_not_found")
}

fn error_body<R: BufRead>(
    reader: R,
    headers: &[httparse::Header<'_>],
    time: &Time<'_>,
) -> Option<Vec<u8>> {
    let body = Body {
        inner: reader,
        framing: framing(headers).ok()?,
        chunk_header: Vec::new(),
    };
    let now = Instant::now();
    let event = time.event.get();
    // 错误正文只补充详情，留出让已知拒绝到达中心的时间。
    let limit = event
        .checked_sub(REJECTION_DELIVERY_RESERVE)?
        .min(now + ERROR_READ_LIMIT);
    if limit <= now {
        return None;
    }
    time.event.set(limit);
    let mut bytes = Vec::new();
    let read = body.take(ERROR_LIMIT as u64 + 1).read_to_end(&mut bytes);
    time.event.set(event);
    if read.is_err() || bytes.len() > ERROR_LIMIT {
        return None;
    }
    Some(bytes)
}

pub(super) fn error_json<R: BufRead>(
    reader: R,
    headers: &[httparse::Header<'_>],
    time: &Time<'_>,
) -> Option<serde_json::Value> {
    serde_json::from_slice(&error_body(reader, headers, time)?).ok()
}

// 只提取带明确标签的计数，不把上游消息、请求片段或标识带给客户端。
fn input_limit(body: &serde_json::Value) -> InputLimit {
    fn count(text: &str, label: &str) -> Option<u64> {
        text.split(label).skip(1).find_map(|tail| {
            let value = tail.trim_start_matches([' ', '\t', ':', '=', '"', '[', '(']);
            let digits = value.bytes().take_while(u8::is_ascii_digit).count();
            let rest = &value[digits..];
            if rest.starts_with(['.', ',']) && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            value[..digits].parse().ok()
        })
    }
    for item in [&body["error"], body] {
        let message = item.as_str()
            .or_else(|| item["message"].as_str())
            .or_else(|| item["error_msg"].as_str())
            .unwrap_or_default();
        let max = item["max_input_length"].as_u64().or_else(|| count(message, "max input length"));
        let current = item["current_input_length"].as_u64().or_else(|| count(message, "current input length"));
        if let (Some(max), Some(current)) = (max, current) {
            if max > 0 && current > max {
                return InputLimit::Tokens { max, current };
            }
        }
    }
    InputLimit::Unknown
}

pub(super) fn stream_fault(error: &serde_json::Value, retry: Option<u64>) -> Fault {
    if model_missing(error) {
        return Fault::UnknownModel;
    }
    // 只采信明确的结构化分类，不能根据报错正文推断权限、限流范围或请求错误。
    for field in ["code", "type"] {
        match error[field].as_str() {
            Some("global_rate_limit" | "rate_limit" | "rate_limit_exceeded"
                | "rate_limit_error" | "node_quota_exhausted" | "node_quota_exceeded") => {
                return rate(error, retry);
            }
            Some("invalid_request" | "invalid_request_error" | "invalid_parameter") => {
                return Fault::Invalid;
            }
            Some("context_length_exceeded" | "request_too_large") => {
                return Fault::TooLarge(input_limit(error));
            }
            Some("permission_denied" | "permission_error" | "forbidden") => {
                return Fault::Forbidden;
            }
            _ => (),
        }
    }
    Fault::Broken
}

fn rate(error: &serde_json::Value, retry: Option<u64>) -> Fault {
    // 只有明确标明是节点额度的结构化码才允许换机。信息文本或普通 429 不足以判定范围。
    if matches!(
        error["code"].as_str(),
        Some("node_quota_exhausted" | "node_quota_exceeded")
    ) {
        Fault::Quota(retry.or_else(|| {
            let reset = &error["reset_at"];
            from_date(reset.as_i64().or_else(|| {
                chrono::DateTime::parse_from_rfc3339(reset.as_str()?)
                    .ok()
                    .map(|dt| dt.timestamp())
            })?)
        }))
    } else {
        Fault::Rate(retry)
    }
}

pub(super) fn response_head(reader: &mut impl BufRead, time: &Time<'_>) -> Result<Vec<u8>, Fault> {
    let mut storage = Vec::new();
    loop {
        let previous = storage.len();
        line(reader, &mut storage, HEADER_LIMIT).map_err(|err| time.io_fault(&err))?;
        if matches!(&storage[previous..], b"\r\n" | b"\n") {
            break;
        }
    }
    Ok(storage)
}

pub(super) fn parse_head<'a>(
    storage: &'a [u8],
    slots: &'a mut [httparse::Header<'a>],
    time: &Time<'_>,
) -> Result<httparse::Response<'a, 'a>, Fault> {
    let mut head = httparse::Response::new(slots);
    if !head
        .parse(storage)
        .map_err(|_| Fault::Broken)?
        .is_complete()
    {
        return Err(Fault::Broken);
    }
    time.check()?;
    Ok(head)
}

pub(super) fn event_body<R: BufRead>(
    reader: R,
    headers: &[httparse::Header<'_>],
) -> Result<impl Read, Fault> {
    let media_type = header(headers, "Content-Type")?.and_then(|h| h.split(';').next());
    if !media_type.is_some_and(|h| h.trim().eq_ignore_ascii_case("text/event-stream")) {
        return Err(Fault::Broken);
    }
    Ok(Body {
        inner: reader,
        framing: framing(headers)?,
        chunk_header: Vec::new(),
    })
}

pub(super) fn response<R: BufRead>(
    mut reader: R,
    time: &Time<'_>,
    service_retry_after: &mut Option<u64>,
) -> Result<impl Read + use<R>, Fault> {
    let storage = response_head(&mut reader, time)?;
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let head = parse_head(&storage, &mut slots, time)?;
    let retry = || {
        header(head.headers, "Retry-After")
            .ok()
            .flatten()
            .and_then(retry_after)
    };
    if head.code != Some(200) {
        tracing::warn!(
            component = "codeagent",
            event = "codeagent_gateway_http_status",
            http_status = head.code,
            "上游网关返回非成功状态"
        );
    }
    match head.code {
        Some(200) => {
            let input = event_body(reader, head.headers)?;
            *service_retry_after = retry();
            Ok(input)
        }
        Some(503) => {
            *service_retry_after = retry();
            Err(Fault::Broken)
        }
        Some(401) => Err(Fault::Auth),
        Some(403) => Err(Fault::Forbidden),
        Some(408) => Err(Fault::Timeout),
        Some(code @ 400..=499) => {
            let body = error_body(reader, head.headers, time);
            // 状态已确认；首输出时限或详情截断不能把拒绝改成可换机的超时。
            if Instant::now() >= time.deadline {
                return Err(Fault::Deadline);
            }
            let bytes = body.as_deref().unwrap_or_default();
            let parsed = serde_json::from_slice::<serde_json::Value>(bytes);
            if code == 413 {
                let detail = match parsed {
                    Ok(value) => input_limit(&value),
                    Err(_) => String::from_utf8(body.unwrap_or_default())
                        .map_or(InputLimit::Unknown, |text| input_limit(&serde_json::Value::String(text))),
                };
                return Err(Fault::TooLarge(detail));
            }
            let error = &parsed.unwrap_or_default()["error"];
            Err(if code == 429 {
                rate(error, retry())
            } else if model_missing(error) {
                Fault::UnknownModel
            } else if code == 404 {
                Fault::UpstreamNotFound
            } else {
                Fault::Invalid
            })
        }
        _ => Err(Fault::Broken),
    }
}

#[derive(Default)]
pub(super) struct Sse {
    data: Vec<u8>,
    line: Vec<u8>,
    skip_lf: bool,
    started: bool,
}

impl Sse {
    pub(super) fn next(
        &mut self,
        reader: &mut impl BufRead,
        time: &Time<'_>,
    ) -> Result<&[u8], Fault> {
        self.data.clear();
        let mut found = false;
        loop {
            self.read_line(reader, time)?;
            let mut bytes = self.line.as_slice();
            if !self.started {
                self.started = true;
                bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
            }
            if bytes.is_empty() && found {
                return Ok(&self.data);
            }
            if let Some(value) = bytes
                .strip_prefix(b"data:")
                .or_else(|| (bytes == b"data").then_some(&b""[..]))
            {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                if value.len() + usize::from(found) > EVENT_LIMIT.saturating_sub(self.data.len()) {
                    return Err(Fault::Broken);
                }
                if found {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                found = true;
            }
        }
    }

    fn read_line(&mut self, reader: &mut impl BufRead, time: &Time<'_>) -> Result<(), Fault> {
        self.line.clear();
        loop {
            time.check()?;
            let bytes = reader.fill_buf().map_err(|err| time.io_fault(&err))?;
            if bytes.is_empty() {
                return Err(Fault::Broken);
            }
            if std::mem::take(&mut self.skip_lf) && bytes[0] == b'\n' {
                reader.consume(1);
                continue;
            }
            let end = bytes.iter().position(|b| matches!(*b, b'\r' | b'\n'));
            let len = end.unwrap_or(bytes.len());
            if len > EVENT_LIMIT.saturating_sub(self.line.len()) {
                return Err(Fault::Broken);
            }
            self.line.extend_from_slice(&bytes[..len]);
            self.skip_lf = end.is_some_and(|i| bytes[i] == b'\r');
            reader.consume(len + usize::from(end.is_some()));
            if end.is_some() {
                return Ok(());
            }
        }
    }
}
