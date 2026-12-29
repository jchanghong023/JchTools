//! CS-20：作为普通客户端访问固定中心，仅读取有界 SSE 事件，不保存正文。
use super::super::{has_output, http, response, transport, Fault, IO_POLL};
use crate::sharing::{FIRST_OUTPUT_LIMIT, OUTPUT_IDLE_LIMIT, REQUEST_LIMIT};
use serde_json::{json, Value};
use std::cell::Cell;
use std::io::{self, BufReader, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

const QUESTIONS: [&str; 2] = [
    "12 个外观相同的球中恰有一个重量异常，可能偏重也可能偏轻。只能使用无砝码天平称量三次。请给球编号，给出每一步称量方案及各结果对应的下一步，用表格或分支说明如何识别异常球和轻重，并验证所有 24 种情况都能区分。",
    "100 名囚犯和 100 个抽屉分别编号 1 至 100。每个抽屉随机放入一张不同的囚犯号码，所有排列等可能。每人单独进入，至多打开 50 个抽屉，离开时恢复原状。开始前可约定策略，之后不能交流。所有人都找到自己的号码才算成功。请给出循环查找策略，用具体排列示例说明，推导全员成功概率，并与每人独立随机选择 50 个抽屉比较。",
];

pub(super) struct Request {
    client: Client,
    bodies: [String; 2],
}

pub(in crate::sharing::gateway) trait IoStream:
    Read + Write + Send
{
}
impl<T: Read + Write + Send> IoStream for T {}

pub(in crate::sharing::gateway) type BoxedStream = Box<dyn IoStream>;

pub(in crate::sharing::gateway) type Connector =
    Arc<dyn Fn(&str, u16, Duration, &dyn Fn() -> bool) -> Result<BoxedStream, Fault> + Send + Sync>;

pub(in crate::sharing::gateway) struct Client {
    target: (&'static str, u16),
    header: String,
    connector: Connector,
}

fn default_connector() -> Connector {
    Arc::new(|host, port, timeout, cancel| {
        let socket = transport::tcp(host, port, timeout, cancel)?;
        socket
            .set_read_timeout(Some(IO_POLL))
            .map_err(|_| Fault::Offline)?;
        socket
            .set_write_timeout(Some(IO_POLL))
            .map_err(|_| Fault::Offline)?;
        Ok(Box::new(socket) as BoxedStream)
    })
}

#[derive(Debug)]
pub(in crate::sharing::gateway) struct Sample {
    pub first: Duration,
    pub output: Option<u64>,
    pub generation: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ErrorCode {
    ModelNotFound,
    UpstreamNotFound,
    GlobalRateLimit,
    Other,
}

impl ErrorCode {
    fn from_error(value: &Value) -> Self {
        match value["error"]["code"].as_str() {
            Some("model_not_found") => Self::ModelNotFound,
            Some("upstream_not_found") => Self::UpstreamNotFound,
            Some("global_rate_limit") => Self::GlobalRateLimit,
            _ => Self::Other,
        }
    }
}

#[derive(Debug)]
pub(super) enum Failure {
    Http(u16, Option<u64>, ErrorCode),
    Stream(Fault),
}
impl From<Fault> for Failure {
    fn from(fault: Fault) -> Self {
        Self::Stream(fault)
    }
}

pub(super) type Outcome = Result<Sample, Failure>;

impl Request {
    #[cfg(test)]
    pub(super) fn with_connector(
        account: &str,
        model: &str,
        target: (&'static str, u16),
        connector: Connector,
    ) -> Self {
        Self {
            client: Client::with_connector(account, target, connector),
            bodies: QUESTIONS.map(|q| {
                json!({
                    "model": model, "messages": [{"role":"user","content":q}],
                    "stream": true, "stream_options": {"include_usage":true}
                })
                .to_string()
            }),
        }
    }

    pub(super) fn new(account: &str, model: &str, target: (&'static str, u16)) -> Self {
        Self {
            client: Client::new(account, target),
            bodies: QUESTIONS.map(|q| {
                json!({
                    "model": model, "messages": [{"role":"user","content":q}],
                    "stream": true, "stream_options": {"include_usage":true}
                })
                .to_string()
            }),
        }
    }

    pub(super) fn run(
        &self,
        index: usize,
        started: Instant,
        cancel: &dyn Fn() -> bool,
        mut preview: impl FnMut(&str, &str),
    ) -> Outcome {
        let time = http::Time::new(started + REQUEST_LIMIT, cancel, started);
        time.set_event_deadline(started + FIRST_OUTPUT_LIMIT);
        self.client.complete(
            &self.bodies[index],
            started,
            &time,
            |delta| {
                let thinking = delta["reasoning_content"].as_str().unwrap_or_default();
                let answer = delta["content"].as_str().unwrap_or_default();
                if !thinking.is_empty() || !answer.is_empty() {
                    preview(thinking, answer);
                }
            },
        )
    }
}

impl Client {
    pub(in crate::sharing::gateway) fn new(account: &str, target: (&'static str, u16)) -> Self {
        Self::with_connector(account, target, default_connector())
    }

    pub(in crate::sharing::gateway) fn with_connector(
        account: &str,
        target: (&'static str, u16),
        connector: Connector,
    ) -> Self {
        let (host, port) = target;
        Self {
            target,
            header: format!("POST /v1/chat/completions HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {account}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nConnection: close\r\n"),
            connector,
        }
    }

    fn complete(
        &self,
        body: &str,
        started: Instant,
        time: &http::Time<'_>,
        observe: impl FnMut(&Value),
    ) -> Outcome {
        let (host, port) = self.target;
        let timeout = time.remaining()?.min(Duration::from_secs(2));
        let socket = (self.connector)(host, port, timeout, &|| time.check().is_err())
            .map_err(|fault| time.check().err().unwrap_or(fault))?;
        time.check()?;
        let mut io = http::Bounded(socket, time);
        write!(
            io,
            "{}Content-Length: {}\r\n\r\n{body}",
            self.header,
            body.len()
        )
        .map_err(|e| time.io_fault(&e))?;
        receive(io, started, time, observe)
    }
}

struct Arrival<'a, R> {
    stream: R,
    last: &'a Cell<Instant>,
}

impl<R: Read> Read for Arrival<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let size = self.stream.read(bytes)?;
        if size != 0 {
            self.last.set(Instant::now());
        }
        Ok(size)
    }
}

pub(super) fn receive(
    stream: impl Read,
    started: Instant,
    time: &http::Time<'_>,
    mut observe: impl FnMut(&Value),
) -> Outcome {
    let arrival = Cell::new(started);
    let mut reader = BufReader::new(Arrival { stream, last: &arrival });
    let storage = http::response_head(&mut reader, time)?;
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let head = http::parse_head(&storage, &mut slots, time)?;
    let status = head.code.ok_or(Fault::Broken)?;
    if status != 200 {
        let delay = http::header(head.headers, "Retry-After")
            .ok()
            .flatten()
            .and_then(http::retry_after);
        let code = if matches!(status, 404 | 429) {
            let body = http::error_json(reader, head.headers, time);
            time.check()?;
            body.as_ref().map_or(ErrorCode::Other, ErrorCode::from_error)
        } else {
            ErrorCode::Other
        };
        return Err(Failure::Http(status, delay, code));
    }
    let mut input = BufReader::new(http::event_body(reader, head.headers)?);
    let mut sse = http::Sse::default();
    let mut first = None;
    let mut output = None;
    let mut generation_start = None;
    let mut generation = Duration::ZERO;
    let mut finished = false;
    loop {
        let data = sse.next(&mut input, time)?;
        let text = str::from_utf8(data).map_err(|_| Fault::Broken)?.trim();
        if text == "[DONE]" {
            return Ok(Sample {
                first: first.filter(|_| finished).ok_or(Fault::Broken)?,
                output,
                generation,
            });
        }
        if text.is_empty() {
            continue;
        }
        let mut chunk: Value = serde_json::from_str(text).map_err(|_| Fault::Broken)?;
        if !chunk["error"].is_null() {
            return Err(match ErrorCode::from_error(&chunk) {
                ErrorCode::ModelNotFound => Fault::UnknownModel,
                ErrorCode::UpstreamNotFound => Fault::UpstreamNotFound,
                _ => Fault::Broken,
            }.into());
        }
        if let Some((usage, _)) = response::usage(&chunk["usage"]) {
            output = Some(usage.output);
        }
        if !response::choices(&mut chunk)? {
            continue;
        }
        if finished {
            return Err(Fault::Broken.into());
        }
        if has_output(&chunk) {
            time.set_event_deadline(arrival.get() + OUTPUT_IDLE_LIMIT);
        }
        let choice = &chunk["choices"][0];
        // 速度按首末输出片段的间隔计算，首正文耗时单独记录。
        if ["content", "reasoning_content"].iter().any(|field| {
            choice["delta"][*field]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        }) {
            let received = arrival.get();
            generation = received.saturating_duration_since(*generation_start.get_or_insert(received));
        }
        if choice["delta"]["content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            && first.is_none()
        {
            first = Some(arrival.get().saturating_duration_since(started));
        }
        observe(&choice["delta"]);
        if let Some(reason) = choice["finish_reason"].as_str() {
            if reason != "stop" {
                return Err(Fault::Broken.into());
            }
            finished = true;
        }
    }
}
