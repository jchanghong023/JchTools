use std::io::{BufReader, Read, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{transport, Event, Fault, Sample, Totals};

mod http;
pub mod model_test;
mod request;
mod response;
#[cfg(test)]
mod tests;

pub(super) use response::{Aggregator, ClientResponse};

const HOST: &str = "snapengine.cida.cce.prod-szv-y.dragon.tools.huawei.com";
const PORT: u16 = 443;
const PATH: &str = "/api/v2/chat/completions";
const IO_POLL: Duration = Duration::from_millis(200);

pub(super) fn validate(body: &mut Value, models: &[String]) -> Result<(), Fault> {
    request::normalize(body)?;
    request::build(body)?;
    let model = body["model"].as_str().ok_or(Fault::Invalid)?;
    if models.iter().any(|item| item == model) {
        Ok(())
    } else {
        Err(Fault::UnknownModel)
    }
}

fn connect_gateway(time: &http::Time<'_>, remaining: Duration) -> Result<impl Read + Write, Fault> {
    let socket = transport::https(HOST, PORT, remaining, &|| time.check().is_err())
        .map_err(|fault| time.check().err().unwrap_or(fault))?;
    socket
        .sock
        .set_read_timeout(Some(IO_POLL))
        .map_err(|_| Fault::Broken)?;
    socket
        .sock
        .set_write_timeout(Some(IO_POLL))
        .map_err(|_| Fault::Broken)?;
    Ok(socket)
}

pub(super) fn probe(
    model: &str,
    token: &str,
    deadline: Instant,
    emit: &mut dyn FnMut(Event) -> bool,
    cancel: &dyn Fn() -> bool,
) -> Result<(), Fault> {
    probe_with(connect_gateway, model, token, deadline, emit, cancel)
}

pub(super) fn probe_body(model: &str) -> Value {
    json!({
        "model":model,"messages":[{"role":"user","content":"请回复 OK。"}],
        "max_tokens":16,"thinking":{"type":"disabled"},
    })
}

fn probe_text(chunk: &Value) -> bool {
    chunk["choices"][0]["delta"]["content"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
}

#[derive(Default)]
pub(super) struct ProbeAnswer {
    text: bool,
    stopped: bool,
    refused: bool,
}

impl ProbeAnswer {
    pub(super) fn observe(&mut self, chunk: &Value) {
        let choice = &chunk["choices"][0];
        self.text |= probe_text(chunk);
        self.stopped |= choice["finish_reason"] == "stop";
        self.refused |= choice["delta"]["refusal"]
            .as_str()
            .is_some_and(|text| !text.is_empty());
    }

    pub(super) fn valid(&self) -> bool {
        self.text && self.stopped && !self.refused
    }
}

fn probe_with<S: Read + Write>(
    connect: impl FnOnce(&http::Time<'_>, Duration) -> Result<S, Fault>,
    model: &str,
    token: &str,
    deadline: Instant,
    emit: &mut dyn FnMut(Event) -> bool,
    cancel: &dyn Fn() -> bool,
) -> Result<(), Fault> {
    let body = probe_body(model);
    let mut answer = ProbeAnswer::default();
    let (_, fault) = call_with(
        connect,
        &body,
        token,
        deadline,
        &mut |event| {
            if let Event::Chunk(chunk) = &event {
                answer.observe(chunk);
            }
            emit(event)
        },
        cancel,
    );
    match fault {
        Some(fault) => Err(fault),
        None if answer.valid() => Ok(()),
        None => {
            tracing::warn!(event = "codeagent_probe_invalid", %model, text = answer.text,
                stopped = answer.stopped, refused = answer.refused, "上游探测未正常返回有效正文");
            Err(Fault::Broken)
        }
    }
}

pub(super) fn call(
    body: &Value,
    token: &str,
    deadline: Instant,
    emit: &mut dyn FnMut(Event) -> bool,
    cancel: &dyn Fn() -> bool,
) -> (Sample, Option<Fault>) {
    call_with(connect_gateway, body, token, deadline, emit, cancel)
}

fn call_with<S: Read + Write>(
    connect: impl FnOnce(&http::Time<'_>, Duration) -> Result<S, Fault>,
    body: &Value,
    token: &str,
    deadline: Instant,
    emit: &mut dyn FnMut(Event) -> bool,
    cancel: &dyn Fn() -> bool,
) -> (Sample, Option<Fault>) {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span =
        jchtools_foundation::logging::operation_span_with_id("codeagent", "gateway", &operation_id);
    let _entered = span.enter();
    tracing::info!(
        component = "codeagent",
        event = "codeagent_gateway_started",
        host = HOST,
        port = PORT,
        path = PATH,
        method = "POST",
        model = body["model"].as_str().unwrap_or(""),
        "开始连接上游网关"
    );
    let mut result = Call {
        emit,
        sample: Sample::default(),
        started: Instant::now(),
        created: None,
    };
    let time = http::Time::new(deadline, cancel, result.started);
    let status = result.run_with(connect, body, token, &time);
    if status.is_ok() {
        tracing::info!(
            component = "codeagent",
            event = "codeagent_gateway_completed",
            elapsed_ms = milliseconds(result.started.elapsed()),
            first_ms = result.sample.first_ms,
            "网关响应完成"
        );
    }
    if let Err(fault) = status {
        tracing::warn!(
            event = "codeagent_gateway_result_failed",
            ?fault,
            elapsed_ms = milliseconds(result.started.elapsed()),
            "网关调用结束"
        );
    }
    result.sample.cancelled = status == Err(Fault::Cancelled);
    result.sample.success = status.is_ok();
    (result.sample, status.err())
}

struct Call<'a> {
    emit: &'a mut dyn FnMut(Event) -> bool,
    sample: Sample,
    started: Instant,
    created: Option<Value>,
}

impl Call<'_> {
    fn log_failure(&self, stage: &'static str, fault: Fault) {
        if fault != Fault::Cancelled {
            tracing::warn!(
                component = "codeagent",
                event = "codeagent_gateway_failed",
                stage,
                ?fault,
                elapsed_ms = milliseconds(self.started.elapsed()),
                "网关调用失败"
            );
        }
    }

    fn run_with<S: Read + Write>(
        &mut self,
        connect: impl FnOnce(&http::Time<'_>, Duration) -> Result<S, Fault>,
        body: &Value,
        token: &str,
        time: &http::Time<'_>,
    ) -> Result<(), Fault> {
        time.check()?;
        // 拒绝控制字符，避免将无效本机凭据变成额外的 HTTP 头。
        if token.is_empty() || token.bytes().any(|c| c.is_ascii_control()) {
            return Err(Fault::NoCredential);
        }
        let payload = serde_json::to_vec(&request::build(body)?).map_err(|_| Fault::Invalid)?;
        let remaining = time.remaining()?.min(super::CONNECT_LIMIT);
        let socket =
            connect(time, remaining).inspect_err(|fault| self.log_failure("connect", *fault))?;
        self.exchange(socket, token, &payload, time)
    }

    fn exchange(
        &mut self,
        socket: impl Read + Write,
        token: &str,
        body: &[u8],
        time: &http::Time<'_>,
    ) -> Result<(), Fault> {
        time.check()?;
        time.set_event_deadline(Instant::now() + super::FIRST_OUTPUT_LIMIT);
        self.send(Event::Started)?;
        let mut io = http::Bounded(socket, time);
        write!(io, "POST {PATH} HTTP/1.1\r\nHost: {HOST}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nX-Auth-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .and_then(|()| io.write_all(body))
            .and_then(|()| io.flush())
            .map_err(|err| time.io_fault(&err))
            .inspect_err(|fault| self.log_failure("http_send", *fault))?;
        let input = http::response(BufReader::new(io), time, &mut self.sample.retry_after)
            .inspect_err(|fault| self.log_failure("http_response", *fault))?;
        let retry_after = self.sample.retry_after.take();
        let mut usage = None;
        let status = self
            .events(BufReader::new(input), time, &mut usage, retry_after)
            .inspect_err(|fault| self.log_failure("sse", *fault));
        if let Some((totals, usage)) = usage {
            // 统计报告独立于回复和取消；即使失败也保留已实际收到的有效用量。
            let sent = self.send(Event::Usage(totals));
            if status.is_ok() {
                sent?;
                self.send(Event::Chunk(
                    json!({"choices":[],"usage":usage,"created":self.created}),
                ))?;
            }
        }
        status
    }

    fn send(&mut self, event: Event) -> Result<(), Fault> {
        if (self.emit)(event) {
            Ok(())
        } else {
            Err(Fault::Cancelled)
        }
    }

    fn events(
        &mut self,
        mut input: impl std::io::BufRead,
        time: &http::Time<'_>,
        usage: &mut Option<(Totals, Value)>,
        retry_after: Option<u64>,
    ) -> Result<(), Fault> {
        let mut sse = http::Sse::default();
        let mut tools = response::ToolIdentities::default();
        let mut finished = false;
        let mut generation_start = None;
        loop {
            let bytes = sse.next(&mut input, time)?;
            let text = str::from_utf8(bytes).map_err(|_| Fault::Broken)?.trim();
            if text == "[DONE]" {
                return if finished && tools.complete() {
                    Ok(())
                } else {
                    Err(Fault::Broken)
                };
            }
            if text.is_empty() {
                continue;
            }
            let mut chunk: Value = serde_json::from_str(text).map_err(|_| Fault::Broken)?;
            if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
                return Err(http::stream_fault(error, retry_after));
            }
            let now = Instant::now();
            if let Some(current) = response::usage(&chunk["usage"]) {
                *usage = Some(current);
                if chunk.get("choices").is_none() {
                    continue;
                }
            }
            if !response::choices(&mut chunk)? {
                continue;
            }
            if finished {
                return Err(Fault::Broken);
            }
            finished = chunk["choices"][0]["finish_reason"].is_string();
            let created = self.created.get_or_insert_with(|| {
                chunk["created"]
                    .as_u64()
                    .map_or_else(|| json!(chrono::Utc::now().timestamp()), |n| json!(n))
            });
            chunk["created"] = created.clone();
            if has_output(&chunk) {
                time.set_event_deadline(now + super::OUTPUT_IDLE_LIMIT);
            }
            if tools.observe(&chunk)? {
                let first = *generation_start.get_or_insert(now);
                self.sample.generation_ms = milliseconds(now.duration_since(first));
            }
            if self.sample.first_ms.is_none() && probe_text(&chunk) {
                self.sample.first_ms = Some(milliseconds(now.duration_since(self.started)));
            }
            self.send(Event::Chunk(chunk))?;
        }
    }
}

// 中心和网关共用同一判据，角色、心跳、用量和空增量不延长等待。
pub(super) fn has_output(chunk: &Value) -> bool {
    let delta = &chunk["choices"][0]["delta"];
    let nonempty = |value: &Value| value.as_str().is_some_and(|s| !s.is_empty());
    nonempty(&delta["content"])
        || nonempty(&delta["reasoning_content"])
        || nonempty(&delta["refusal"])
        || delta["tool_calls"].as_array().is_some_and(|calls| {
            calls.iter().any(|call| {
                nonempty(&call["id"])
                    || nonempty(&call["function"]["name"])
                    || nonempty(&call["function"]["arguments"])
            })
        })
}

fn milliseconds(value: Duration) -> u64 {
    u64::try_from(value.as_millis()).unwrap_or(u64::MAX)
}
