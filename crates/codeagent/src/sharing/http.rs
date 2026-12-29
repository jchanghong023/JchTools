//! CS-03/07/11：每条 HTTP 连接只受理一个请求；节点升级独占连接。
use super::{
    day, gateway, node, settings, software_usage, transport, wire, Catalog, Config, Fault,
    Runtime, Snapshot, Uuid,
};
use crate::service_exit::Task;
use serde_json::{json, Value};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use wire::websocket::ConnStream;

const MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_HEAD: usize = 32 * 1024;
// 丢弃上限覆盖常规请求和略超限的请求，不信任声明的 Content-Length。
const REJECT_DRAIN_BYTES: usize = MAX_BODY + 32 * 1024;
const REJECT_DRAIN_TIME: Duration = Duration::from_secs(1);
const PROBE: Duration = Duration::from_secs(15);
const BODY_POLL: Duration = Duration::from_millis(200);

pub(super) fn listen(listener: TcpListener, rt: &Arc<Runtime>, stop: &Arc<AtomicBool>) {
    listen_with(
        move || listener.accept(),
        rt,
        stop,
        |socket: &TcpStream| socket.set_nonblocking(false),
        |socket| {
            let _ = socket.set_nodelay(true);
        },
    );
}

fn listen_with<S: ConnStream + Send + 'static>(
    mut accept: impl FnMut() -> io::Result<(S, SocketAddr)>,
    rt: &Arc<Runtime>,
    stop: &Arc<AtomicBool>,
    make_blocking: impl Fn(&S) -> io::Result<()>,
    set_nodelay: impl Fn(&S),
) {
    let mut workers = Vec::new();
    let mut probes = Vec::new();
    let mut next_recovery = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if Instant::now() >= next_recovery {
            probes.retain(|h: &thread::JoinHandle<()>| !h.is_finished());
            probes.extend(rt.pool.recover_due(stop, &rt.node.intake));
            next_recovery = Instant::now() + Duration::from_millis(200);
        }
        workers.retain(|(thread, _): &(thread::JoinHandle<()>, S)| !thread.is_finished());
        match accept() {
            Ok((socket, addr)) => {
                // Windows accept 继承监听套接字的非阻塞模式，HTTP 使用有超时的阻塞读写。
                if workers.len() >= 256 || make_blocking(&socket).is_err() {
                    continue;
                }
                let Ok(shutdown) = socket.clone_stream() else {
                    continue;
                };
                let rt = rt.clone();
                let stop = stop.clone();
                set_nodelay(&socket);
                let work = thread::Builder::new()
                    .name("sharing-http".into())
                    .spawn(move || {
                        let _ = serve(socket, rt, stop, &addr.ip().to_string());
                    });
                if let Ok(handle) = work {
                    workers.push((handle, shutdown));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted
                | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::TimedOut) => {
                // Windows 的 accept 会在客户端建立后立即取消时返回连接重置等瞬态错误，
                // 监听套接字仍然有效，不能因此永久停止中心服务。
                tracing::warn!(event = "sharing_accept_retry", kind = ?e.kind(),
                    os_code = e.raw_os_error(), "中心监听遇到瞬态连接错误，继续监听");
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                tracing::error!(event = "sharing_accept_failed", kind = ?e.kind(),
                    os_code = e.raw_os_error(), "中心监听中止");
                break;
            }
        }
    }
    drop(accept);
    stop.store(true, Ordering::Release);
    for probe in probes {
        let _ = probe.join();
    }
    let end = Instant::now() + Duration::from_secs(1);
    while workers.iter().any(|(h, _)| !h.is_finished()) && Instant::now() < end {
        thread::sleep(Duration::from_millis(10));
    }
    for (_, socket) in &mut workers {
        socket.shutdown_both();
    }
    for (worker, _) in workers {
        let _ = worker.join();
    }
}

fn read_head<S: ConnStream>(reader: &mut S, deadline: Instant) -> io::Result<(Vec<u8>, usize)> {
    read_head_with(|buf| {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut)?;
        reader.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        reader.read(buf)
    })
}

fn read_head_with(
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<(Vec<u8>, usize)> {
    let mut bytes = Vec::with_capacity(4096);
    let mut buf = [0; 4096];
    loop {
        let start = bytes.len().saturating_sub(3);
        let n = read(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes[start..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|n| start + n + 4)
            .filter(|n| *n <= MAX_HEAD)
        {
            return Ok((bytes, end));
        }
        if bytes.len() >= MAX_HEAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
}
#[derive(Debug)]
enum UploadFailure {
    Deadline,
    Stopped,
    Io(io::Error),
}

impl UploadFailure {
    fn into_io(self) -> io::Error {
        match self {
            Self::Deadline => io::ErrorKind::TimedOut.into(),
            Self::Stopped => io::ErrorKind::Interrupted.into(),
            Self::Io(error) => error,
        }
    }
}

fn read_body<S: ConnStream>(
    stream: &mut S,
    body: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), UploadFailure> {
    let mut filled = 0;
    while filled < body.len() {
        if stop.load(Ordering::Acquire) {
            return Err(UploadFailure::Stopped);
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(UploadFailure::Deadline)?;
        stream
            .set_read_timeout(Some(left.min(BODY_POLL).max(Duration::from_millis(1))))
            .map_err(UploadFailure::Io)?;
        match stream.read(&mut body[filled..]) {
            Ok(0) => return Err(UploadFailure::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(count) => filled += count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(UploadFailure::Io(error)),
        }
    }
    Ok(())
}
fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Option<&'a str> {
    let mut matches = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = matches.next()?.value;
    if matches.next().is_some() {
        return None;
    }
    std::str::from_utf8(value).ok()
}
fn employee<'a>(headers: &[httparse::Header<'a>]) -> Option<&'a str> {
    let (scheme, id) = header(headers, "authorization")?.split_once(' ')?;
    let id = id.trim_start_matches(' ');
    (scheme.eq_ignore_ascii_case("Bearer") && super::allowlist::valid(id)).then_some(id)
}
fn serve<S: ConnStream>(
    stream: S,
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    ip: &str,
) -> io::Result<()> {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "codeagent",
        "sharing_http",
        &operation_id,
    );
    let _entered = span.enter();
    tracing::debug!(event = "sharing_http_connection_received", %ip, "收到共享服务连接");
    let result = serve_request(stream, rt, stop, ip, Instant::now() + super::REQUEST_LIMIT);
    if let Err(e) = &result {
        tracing::warn!(event = "sharing_http_connection_failed", %ip, error_type = ?e.kind(), error_code = ?e.raw_os_error(), "共享服务连接未完成");
    }
    result
}

fn serve_request<S: ConnStream>(
    mut stream: S,
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    ip: &str,
    deadline: Instant,
) -> io::Result<()> {
    stream.set_write_timeout(Some(PROBE))?;
    let (bytes, end) = read_head(&mut stream, Instant::now() + PROBE)?;
    let mut slots = [httparse::EMPTY_HEADER; 96];
    let mut req = httparse::Request::new(&mut slots);
    if !matches!(req.parse(&bytes[..end]), Ok(httparse::Status::Complete(_)))
        || req
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        tracing::warn!(
            event = "sharing_http_request_invalid",
            stage = "headers",
            "共享请求头无效"
        );
        return finish_rejection(&mut stream, |s| failure(s, Fault::Invalid));
    }
    tracing::info!(event = "sharing_http_request_received", %ip,
        method = match req.method { Some("GET") => "GET", Some("POST") => "POST", _ => "other" },
        path = match req.path { Some("/internal/nodes") => "/internal/nodes", Some("/internal/allowlist") => "/internal/allowlist", Some("/internal/monitor") => "/internal/monitor", Some("/internal/usage") => "/internal/usage", Some("/internal/health") => "/internal/health", Some("/v1/models") => "/v1/models", Some("/v1/chat/completions") => "/v1/chat/completions", Some(software_usage::PATH) => software_usage::PATH, _ => "other" }, "收到共享服务请求");
    let is_software_usage = req.path == Some(software_usage::PATH);
    if stop.load(Ordering::Acquire) {
        return finish_rejection(&mut stream, |s| failure(s, Fault::Offline));
    }
    match (req.method, req.path) {
        (Some("GET"), Some("/internal/nodes")) if end == bytes.len() => {
            if rt.node.intake.paused() {
                return finish_rejection(&mut stream, |s| failure(s, Fault::Offline));
            }
            wire::serve(rt, stop, stream, req.headers, ip);
            return Ok(());
        }
        (Some("GET"), Some("/internal/allowlist")) => {
            return match rt.ledger.accounts() {
                Ok(rows) => respond(&mut stream, 200, None, &rows),
                Err(_) => finish_rejection(&mut stream, |s| {
                    error(s, 503, "白名单不可用", "allowlist_unavailable", None)
                }),
            };
        }
        (Some("GET"), Some("/internal/monitor")) => {
            return respond(&mut stream, 200, None, &rt.pool.rows());
        }
        (Some("GET"), Some("/internal/usage")) => {
            return match rt.ledger.snapshot(day()) {
                Ok(snapshot) => respond(&mut stream, 200, None, &snapshot),
                Err(_) => finish_rejection(&mut stream, |s| {
                    error(s, 503, "统计存储不可用", "usage_unavailable", None)
                }),
            }
        }
        (Some("GET"), Some("/internal/health")) => {
            let cfg = rt.catalog();
            let accepting = !rt.node.intake.paused();
            let models: serde_json::Map<_, _> = cfg
                .models
                .iter()
                .map(|m| (m.clone(), json!(if accepting { rt.pool.available(m) } else { 0 })))
                .collect();
            return respond(
                &mut stream,
                200,
                None,
                &json!({"status":"ok","accepting":accepting,"models":models,"catalog":cfg.as_ref()}),
            );
        }
        (Some("GET"), Some("/v1/models"))
        | (Some("POST"), Some("/v1/chat/completions" | software_usage::PATH)) => {}
        _ => {
            return finish_rejection(&mut stream, |s| {
                error(s, 404, "接口不存在", "not_found", None)
            })
        }
    }
    let employee = if is_software_usage {
        None
    } else {
        let Some(employee) = employee(req.headers) else {
            return finish_rejection(&mut stream, |s| {
                error(
                    s,
                    401,
                    "API Key 请填写本人公司账号（字母、数字、下划线）",
                    "invalid_api_key",
                    None,
                )
            });
        };
        match rt.ledger.allowed_account(employee) {
            Ok(Some(account)) => Some(account),
            Ok(None) => {
                return finish_rejection(&mut stream, |s| {
                    error(
                        s,
                        403,
                        "账号不在白名单中，请联系中心节点管理员",
                        "account_not_allowed",
                        None,
                    )
                })
            }
            Err(_) => {
                return finish_rejection(&mut stream, |s| {
                    error(s, 503, "白名单不可用", "allowlist_unavailable", None)
                })
            }
        }
    };
    if req.method == Some("GET") {
        let data: Vec<_> = rt.catalog()
            .models
            .iter()
            .map(|id| json!({"id":id,"object":"model","owned_by":"codeagent","created":0}))
            .collect();
        return respond(
            &mut stream,
            200,
            None,
            &json!({"object":"list","data":data}),
        );
    }
    let Some(size) = header(req.headers, "content-length").and_then(|s| s.parse::<usize>().ok())
    else {
        return finish_rejection(&mut stream, |s| failure(s, Fault::Invalid));
    };
    if size > MAX_BODY {
        return finish_rejection(&mut stream, |s| {
            error(s, 413, "请求超过 8 MiB", "request_too_large", None)
        });
    }
    if bytes.len() - end > size {
        return finish_rejection(&mut stream, |s| failure(s, Fault::Invalid));
    }
    let _work = if is_software_usage {
        None
    } else {
        let Some(work) = rt.node.intake.start(Task::Center) else {
            return finish_rejection(&mut stream, |s| failure(s, Fault::Offline));
        };
        Some(work)
    };
    if header(req.headers, "expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    let mut body = vec![0; size];
    let prefix = bytes.len() - end;
    body[..prefix].copy_from_slice(&bytes[end..]);
    let upload = read_body(&mut stream, &mut body[prefix..], deadline, &stop);
    let Some(employee) = employee else {
        upload.map_err(UploadFailure::into_io)?;
        return receive_software_usage(&mut stream, &rt, &body);
    };
    match upload {
        Err(UploadFailure::Deadline) => {
            tracing::warn!(event = "sharing_http_upload_deadline", stage = "request_body", "请求正文上传达到总时限");
            return finish_rejection(&mut stream, |s| failure(s, Fault::Deadline));
        }
        Err(error) => return Err(error.into_io()),
        Ok(()) if Instant::now() >= deadline => {
            return finish_rejection(&mut stream, |s| failure(s, Fault::Deadline));
        }
        Ok(()) => (),
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(&body) else {
        return finish_rejection(&mut stream, |s| failure(s, Fault::Invalid));
    };
    if let Err(fault) = gateway::validate(&mut body, &rt.catalog().models) {
        return finish_rejection(&mut stream, |s| failure(s, fault));
    }
    chat(&mut stream, &rt, &stop, &employee, &body, deadline)
}

fn receive_software_usage<S: ConnStream>(
    stream: &mut S,
    rt: &Runtime,
    body: &[u8],
) -> io::Result<()> {
    let received = chrono::Local::now();
    let Some(report) = software_usage::Submission::parse(body) else {
        tracing::warn!(event = "software_usage_invalid", stage = "payload", "软件使用上报字段无效，未写入");
        return finish_rejection(stream, |s| failure(s, Fault::Invalid));
    };
    tracing::info!(event = "software_usage_received", account = %report.account, product = %report.product, version = %report.version, "收到软件使用上报");
    if let Err(reason) = rt.ledger.record_software_usage(&report, &received) {
        tracing::warn!(event = "software_usage_store_failed", %reason, "软件使用上报未写入");
        return finish_rejection(stream, |s| {
            error(s, 503, "软件使用统计存储不可用", "software_usage_unavailable", None)
        });
    }
    stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
    tracing::info!(event = "sharing_http_response", status = 204, bytes = 0, "软件使用日已保存，确认响应已写入");
    Ok(())
}

fn finish_rejection<S: ConnStream>(
    stream: &mut S,
    reply: impl FnOnce(&mut S) -> io::Result<()>,
) -> io::Result<()> {
    reply(stream)?;
    // Windows 在仍有入站数据时直接关闭可能用 RST 丢掉响应。先发送 FIN，
    // 让等待读响应的客户端立即读完，再限时限量丢弃仍在上传的数据。
    stream.shutdown_write()?;
    let deadline = Instant::now() + REJECT_DRAIN_TIME;
    let mut remaining = REJECT_DRAIN_BYTES;
    let mut buf = [0; 16 * 1024];
    while remaining > 0 {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if stream
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))
            .is_err()
        {
            break;
        }
        let len = remaining.min(buf.len());
        match stream.read(&mut buf[..len]) {
            Ok(0) | Err(_) => break,
            Ok(n) => remaining -= n,
        }
    }
    Ok(())
}

// 只在实际写出首字节后提交。短写、流帧和刷新都共用请求截止时间。
struct ChatWriter<'a, S, F> {
    stream: &'a mut S,
    stop: &'a AtomicBool,
    deadline: Instant,
    now: F,
    timeout: Option<Duration>,
    committed: bool,
    expired_before_write: bool,
}

impl<'a, S: ConnStream, F: Fn() -> Instant> ChatWriter<'a, S, F> {
    fn new(stream: &'a mut S, stop: &'a AtomicBool, deadline: Instant, now: F) -> Self {
        Self {
            stream, stop, deadline, now, timeout: None,
            committed: false, expired_before_write: false,
        }
    }

    fn prepare_write(&mut self) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let left = self.deadline.saturating_duration_since((self.now)());
        if left.is_zero() {
            // 只有在首次发送前就耗尽预算，才能安全地另发 504。
            self.expired_before_write = !self.committed;
            return Err(io::ErrorKind::TimedOut.into());
        }
        let timeout = Some(left.min(PROBE));
        if self.timeout != timeout {
            self.stream.set_write_timeout(timeout)?;
            self.timeout = timeout;
        }
        Ok(())
    }

    fn event(&mut self, value: &Value) -> io::Result<()> {
        if !self.committed {
            self.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        }
        write!(self, "data: {value}\n\n")?;
        self.flush()
    }

    fn finish_stream(&mut self, result: Result<(), Fault>, request: Uuid) -> io::Result<()> {
        match result {
            Ok(()) => {
                self.write_all(b"data: [DONE]\n\n")?;
                tracing::info!(event = "sharing_http_stream_completed", request_id = %request, "共享流结束标记已写入");
            }
            Err(fault) => {
                if matches!(fault, Fault::UnknownModel | Fault::UpstreamNotFound) {
                    self.event(&error_object(fault.status(), fault.message(), fault_code(fault)))?;
                }
                tracing::warn!(event = "sharing_http_stream_interrupted", request_id = %request, "共享流中断，未发送结束标记");
            }
        }
        Ok(())
    }

    fn deadline_response(&mut self) -> io::Result<()> {
        self.stream.set_write_timeout(Some(PROBE))?;
        failure(self.stream, Fault::Deadline)
    }
}

impl<S: ConnStream, F: Fn() -> Instant> Write for ChatWriter<'_, S, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.prepare_write()?;
        // Winsock 阻塞发送超时后无法确定已发送的字节数，必须结束连接，不重发。
        let n = self.stream.write(bytes)?;
        self.committed |= n > 0;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.prepare_write()?;
        self.stream.flush()
    }
}

fn chat<S: ConnStream>(
    stream: &mut S,
    rt: &Runtime,
    stop: &AtomicBool,
    employee: &str,
    body: &Value,
    deadline: Instant,
) -> io::Result<()> {
    let request = Uuid::new_v4();
    let model = body["model"].as_str().unwrap_or_default();
    let streaming = body["stream"] == true;
    let include = body["stream_options"]["include_usage"] == true;
    let mut aggregate = gateway::Aggregator::default();
    let mut invalid = false;
    let mut peer = stream.clone_stream()?;
    let mut output = ChatWriter::new(stream, stop, deadline, Instant::now);
    let mut write_error = None;
    peer.set_read_timeout(Some(Duration::from_millis(1)))?;
    let last = std::cell::Cell::new(Instant::now());
    let cancelled = || {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        if last.get().elapsed() < Duration::from_millis(100) {
            return false;
        }
        last.set(Instant::now());
        // 不支持流水线，请求读完后对端断开即取消。
        !matches!(&peer.peek(&mut [0]), Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
    };
    let result = rt.pool.dispatch(
        employee,
        request,
        body,
        deadline,
        &mut |chunk| {
            if !streaming {
                invalid = aggregate.push(&chunk).is_err();
                return !invalid;
            }
            let Some(value) = gateway::stream_chunk(chunk, request, model, include) else {
                return true;
            };
            write_error = output.event(&value).err();
            write_error.is_none()
        },
        &cancelled,
    );
    let committed = output.committed;
    if let Some(error) = write_error {
        tracing::warn!(event = "sharing_http_response_failed", request_id = %request, committed, error_type = ?error.kind(), "共享流写入失败，停止转发");
        if output.expired_before_write {
            return output.deadline_response();
        }
        return Err(error);
    }
    if let Err(fault) = result {
        if fault != Fault::Cancelled {
            tracing::error!(
                component = "codeagent",
                event = "codeagent_chat_failed",
                request_id = %request,
                ?fault,
                committed,
                streaming,
                "共享请求未完成"
            );
        }
    }
    if committed {
        return output.finish_stream(result, request);
    }
    if Instant::now() >= deadline {
        return output.deadline_response();
    }
    if invalid {
        return failure(output.stream, Fault::Broken);
    }
    match result {
        Err(e) => failure(output.stream, e),
        Ok(()) if streaming => failure(output.stream, Fault::Broken),
        Ok(()) => match aggregate.finish(request, model) {
            Ok(response) => respond_chat(&mut output, &response),
            Err(e) => failure(output.stream, e),
        },
    }
}

fn respond_chat<S: ConnStream>(
    output: &mut ChatWriter<'_, S, impl Fn() -> Instant>,
    response: &Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(response)?;
    let result = respond_serialized(output, 200, None, &body);
    if result.is_err() && output.expired_before_write {
        return output.deadline_response();
    }
    result
}
fn failure<S: ConnStream>(stream: &mut S, fault: Fault) -> io::Result<()> {
    if let Fault::TooLarge(super::InputLimit::Tokens { max, current }) = fault {
        if max > 0 && current > max {
            let excess = current - max;
            return respond(stream, 413, None, &json!({"error":{
                "type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": format!("输入过长：最多 {max} 个 Token，当前 {current} 个，超出 {excess} 个。请缩短上下文。"),
                "max_input_length": max,
                "current_input_length": current,
                "excess_tokens": excess
            }}));
        }
    }
    error(
        stream,
        fault.status(),
        fault.message(),
        fault_code(fault),
        fault.retry_after(),
    )
}

fn fault_code(fault: Fault) -> &'static str {
    match fault.status() {
        400 => "invalid_request",
        403 => "permission_denied",
        413 => "request_too_large",
        404 if fault == Fault::UpstreamNotFound => "upstream_not_found",
        404 => "model_not_found",
        429 if matches!(fault, Fault::Rate(_)) => "global_rate_limit",
        429 => "rate_limit",
        504 => "deadline_exceeded",
        _ => "service_unavailable",
    }
}

fn error<S: ConnStream>(
    stream: &mut S,
    status: u16,
    message: &str,
    code: &str,
    retry: Option<u64>,
) -> io::Result<()> {
    respond(stream, status, retry, &error_object(status, message, code))
}

fn error_object(status: u16, message: &str, code: &str) -> Value {
    let kind = if status == 429 {
        "rate_limit_error"
    } else if status >= 500 {
        "server_error"
    } else {
        "invalid_request_error"
    };
    json!({"error":{"type":kind,"message":message,"code":code}})
}
fn respond<S: ConnStream>(
    stream: &mut S,
    status: u16,
    retry: Option<u64>,
    value: &impl serde::Serialize,
) -> io::Result<()> {
    let body = serde_json::to_vec(value)?;
    respond_serialized(stream, status, retry, &body)
}

fn respond_serialized<S: Write>(
    stream: &mut S,
    status: u16,
    retry: Option<u64>,
    body: &[u8],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        504 => "Gateway Timeout",
        _ => "Service Unavailable",
    };
    write!(stream,"HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n",body.len())?;
    if let Some(wait) = retry {
        write!(stream, "Retry-After: {wait}\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    let result = stream.write_all(body);
    match &result {
        Ok(()) => {
            tracing::info!(event = "sharing_http_response", status, bytes = body.len(), retry_seconds = ?retry, "共享服务响应已写入")
        }
        Err(e) => {
            tracing::warn!(event = "sharing_http_response_failed", status, error_type = ?e.kind(), error_code = ?e.raw_os_error(), "共享服务响应写入失败")
        }
    }
    result
}

pub(super) fn post_software_usage(report: &software_usage::Submission<'_>) -> io::Result<u16> {
    let (_, port) = settings::target();
    let timeout = Duration::from_secs(2);
    let deadline = Instant::now() + timeout;
    let stream = TcpStream::connect_timeout(&SocketAddr::from((settings::CENTER_IP, port)), timeout)
        .inspect_err(|error| usage_transport_failed("connect", error))?;
    post_usage_stream(stream, report, deadline)
}

fn post_usage_stream<S: ConnStream>(
    mut stream: S,
    report: &software_usage::Submission<'_>,
    deadline: Instant,
) -> io::Result<u16> {
    let (host, port) = settings::target();
    let body = serde_json::to_vec(report)?;
    let head = format!(
        "POST {} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        software_usage::PATH, body.len()
    );
    let sent = (|| -> io::Result<()> {
        for mut remaining in [head.as_bytes(), &body] {
            while !remaining.is_empty() {
                let left = deadline.checked_duration_since(Instant::now())
                    .filter(|left| !left.is_zero())
                    .ok_or(io::ErrorKind::TimedOut)?;
                stream.set_write_timeout(Some(left))?;
                let written = stream.write(remaining)?;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                remaining = &remaining[written..];
            }
        }
        Ok(())
    })();
    sent.inspect_err(|error| usage_transport_failed("write_request", error))?;
    let (bytes, end) = read_head(&mut stream, deadline)
        .inspect_err(|error| usage_transport_failed("read_response", error))?;
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut response = httparse::Response::new(&mut headers);
    let complete = matches!(response.parse(&bytes[..end]), Ok(httparse::Status::Complete(_)));
    response.code
        .filter(|_| complete)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
        .inspect_err(|error| usage_transport_failed("parse_response", error))
}

fn usage_transport_failed(stage: &str, error: &io::Error) {
    tracing::warn!(event = "software_usage_transport_failed", stage, error_type = ?error.kind(), error_code = ?error.raw_os_error(), "软件使用上报传输失败");
}

pub(super) fn query<T: serde::de::DeserializeOwned>(cfg: &Config, path: &str) -> Result<T, Fault> {
    query_cancellable(cfg, path, &|| false)
}

fn query_cancellable<T: serde::de::DeserializeOwned>(
    cfg: &Config,
    path: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<T, Fault> {
    let span = jchtools_foundation::logging::operation_span("codeagent", "sharing_query");
    let _entered = span.enter();
    let (host, port) = cfg.target();
    tracing::info!(event = "sharing_query_requested", %host, port, %path, method = "GET", "请求共享中心数据");
    if cancel() {
        return Err(Fault::Cancelled);
    }
    let stream = transport::tcp(host, port, PROBE, cancel).inspect_err(|fault| {
        tracing::warn!(event = "sharing_query_connect_failed", %host, port, %path, ?fault, "未连接共享中心");
    })?;
    query_stream(cfg, path, stream, cancel)
}

fn query_io<T>(
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
    mut operation: impl FnMut(Duration) -> io::Result<T>,
) -> io::Result<T> {
    loop {
        if cancel() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let timeout = (deadline - now).min(BODY_POLL).max(Duration::from_millis(1));
        match operation(timeout) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => (),
            result => return result,
        }
    }
}

fn query_read<S: ConnStream>(
    stream: &mut S,
    bytes: &mut [u8],
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
) -> io::Result<usize> {
    query_io(deadline, cancel, |timeout| {
        stream.set_read_timeout(Some(timeout))?;
        stream.read(bytes)
    })
}

fn query_stream<T: serde::de::DeserializeOwned, S: ConnStream>(
    cfg: &Config,
    path: &str,
    mut stream: S,
    cancel: &dyn Fn() -> bool,
) -> Result<T, Fault> {
    let deadline = Instant::now() + PROBE;
    let io_fault = |error: &io::Error| {
        if error.kind() == io::ErrorKind::Interrupted {
            Fault::Cancelled
        } else {
            transport::network_error(error)
        }
    };
    let result = (|| {
        let request = format!(
            "GET /internal/{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            cfg.authority()
        );
        let mut remaining = request.as_bytes();
        while !remaining.is_empty() {
            let count = query_io(deadline, cancel, |timeout| {
                stream.set_write_timeout(Some(timeout))?;
                stream.write(remaining)
            })
            .map_err(|error| io_fault(&error))?;
            if count == 0 {
                return Err(Fault::Offline);
            }
            remaining = &remaining[count..];
        }
        let (mut bytes, end) = read_head_with(|buf| query_read(&mut stream, buf, deadline, cancel))
            .map_err(|error| io_fault(&error))?;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut response = httparse::Response::new(&mut headers);
        if !response.parse(&bytes[..end]).map_err(|_| Fault::Broken)?.is_complete() {
            return Err(Fault::Broken);
        }
        tracing::debug!(event = "sharing_query_headers_received", status = ?response.code, "收到共享中心响应头");
        if response.code != Some(200) {
            return Err(Fault::Offline);
        }
        let size = header(response.headers, "content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n <= 32 * 1024 * 1024)
            .ok_or(Fault::Broken)?;
        while bytes.len() < end + size {
            let mut buf = [0; 8192];
            let needed = (end + size - bytes.len()).min(buf.len());
            let n = query_read(&mut stream, &mut buf[..needed], deadline, cancel)
                .map_err(|error| io_fault(&error))?;
            if n == 0 {
                return Err(Fault::Broken);
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        tracing::debug!(event = "sharing_query_response", status = 200, bytes = size, "收到共享中心响应");
        serde_json::from_slice(&bytes[end..end + size]).map_err(|_| Fault::Broken)
    })();
    match &result {
        Ok(_) => tracing::debug!(event = "sharing_query_completed", "共享中心查询完成"),
        Err(fault) => tracing::warn!(event = "sharing_query_failed", ?fault, "共享中心查询失败"),
    }
    result
}

pub fn node_report(
    cfg: &Config,
    cancel: &dyn Fn() -> bool,
) -> Result<(String, Vec<super::NodeRow>), String> {
    query_cancellable(cfg, "monitor", cancel).map_err(|e| format!("中心节点状态不可用：{}", e.message()))
}

pub(super) fn accounts() -> Result<Vec<String>, String> {
    let rows: Vec<String> = query(&Config::default(), "allowlist")
        .map_err(|_| "无法读取白名单，请检查中心连接及版本。")?;
    valid_accounts(rows)
}

fn valid_accounts(rows: Vec<String>) -> Result<Vec<String>, String> {
    if rows.iter().any(|s| !super::allowlist::valid(s)) {
        return Err("中心返回的白名单格式无效。".into());
    }
    Ok(rows)
}

pub fn usage(cfg: &Config) -> Result<Snapshot, String> {
    query(cfg, "usage").map_err(|e| format!("用量统计不可用：{}", e.message()))
}
fn selected(cfg: &Config) -> &str {
    if cfg.selected_model.is_empty() {
        &cfg.model
    } else {
        &cfg.selected_model
    }
}

pub fn test_center(cfg: &Config) -> Result<String, String> {
    test_center_with_sync(cfg).0
}

pub fn test_center_with_sync(cfg: &Config) -> (Result<String, String>, Option<String>) {
    test_center_with(cfg, settings::db, query::<Value>, settings::is_center)
}

fn test_center_with(
    cfg: &Config,
    open: impl FnOnce() -> Result<rusqlite::Connection, String>,
    query: impl FnOnce(&Config, &str) -> Result<Value, Fault>,
    is_center: impl FnOnce() -> bool,
) -> (Result<String, String>, Option<String>) {
    let span = jchtools_foundation::logging::operation_span("codeagent", "center_probe");
    let _entered = span.enter();
    let start = Instant::now();
    let mut synced = None;
    let mut stage = "open_local_catalog_database";
    tracing::info!(event = "codeagent_center_probe_started", "开始测试共享中心");
    let result = (|| {
        let db = open()?;
        stage = "center_health_request";
        let mut health = query(cfg, "health").map_err(|e| format!("中心测试失败：{}", e.message()))?;
        stage = "validate_health_object";
        if !health.is_object() {
            return Err("中心响应无效：健康检查结果不是 JSON 对象".into());
        }
        stage = "decode_catalog";
        let catalog: Catalog = serde_json::from_value(health["catalog"].take())
            .map_err(|_| "中心未提供有效目录，请检查中心版本")?;
        stage = "validate_catalog";
        catalog.validate()?;
        stage = "validate_status";
        if health["status"] != "ok" {
            return Err("中心响应无效：健康状态无效".into());
        }
        let accepting = match health.get("accepting") {
            None => true, // 旧中心没有独立接单状态。
            Some(value) => value.as_bool().ok_or("中心响应无效：接单状态无效")?,
        };
        stage = "validate_node_counts";
        if !catalog.models.iter().all(|id| health["models"][id].is_u64()) {
            return Err("中心响应无效".into());
        }
        if !is_center() {
            stage = "save_local_catalog";
            settings::cache(&db, &catalog, false)?;
        }
        stage = "select_model";
        let requested = selected(cfg);
        let model = if requested.is_empty() || !catalog.models.iter().any(|m| m == requested) {
            &catalog.model
        } else {
            requested
        };
        let count = health["models"][model].as_u64().ok_or("中心响应无效")?;
        synced = Some(model.to_owned());
        let change = if !requested.is_empty() && model != requested {
            "未配置当前模型，原选择已移除，改用默认模型 · "
        } else {
            ""
        };
        tracing::info!(
            event = "codeagent_center_model_selected",
            requested_model = requested,
            effective_model = model,
            used_default = model != requested,
            available_nodes = count,
            accepting,
            "已选择实际测试的模型"
        );
        if !accepting {
            stage = "intake_paused";
            Err(format!("{change}中心可达，模型已配置，当前暂停接单"))
        } else if count == 0 {
            stage = "no_available_nodes";
            Err(format!("{change}中心可达，模型已配置，暂无可用节点"))
        } else {
            Ok(format!("{change}{count} 个可用节点"))
        }
    })();
    let ms = start.elapsed().as_millis();
    if result.is_ok() {
        tracing::info!(event = "codeagent_center_probe_completed", catalog_synced = synced.is_some(), elapsed_ms = %ms, "共享中心测试成功");
    } else {
        tracing::error!(event = "codeagent_center_probe_failed", stage, catalog_synced = synced.is_some(), elapsed_ms = %ms, "共享中心测试未通过");
    }
    (
        result
            .map(|message| format!("{message} · {ms} ms"))
            .map_err(|message| format!("{message}（{ms} ms）")),
        synced,
    )
}

pub fn test_local(cfg: &Config) -> Result<String, String> {
    test_local_with(
        cfg,
        jchtools_foundation::app_exit::paused(),
        settings::manual,
        node::probe,
    )
}

fn test_local_with(
    cfg: &Config,
    paused: bool,
    manual: impl FnOnce(&str, Uuid) -> Result<(), String>,
    probe: impl FnOnce(&str) -> Result<(), Fault>,
) -> Result<String, String> {
    if paused {
        return Err("应用正在退出，暂不受理本机测试".into());
    }
    let start = Instant::now();
    let request_id = Uuid::new_v4();
    let _span = tracing::info_span!(
        "codeagent_local_probe",
        %request_id
    )
    .entered();
    let model = selected(cfg);
    let result = if !cfg.models.iter().any(|id| id == model) {
        Err("请先同步并选择中心模型".to_owned())
    } else if cfg.sharing {
        manual(model, request_id)
    } else {
        probe(model).map_err(|fault| fault.message().to_owned())
    };
    let ms = start.elapsed().as_millis();
    if let Err(fault) = &result {
        tracing::error!(
            component = "codeagent",
            event = "codeagent_local_probe_failed",
            ?fault,
            elapsed_ms = %ms,
            "本机网关测试失败"
        );
    }
    result
        .map(|()| format!("本机 CodeAgent 可用（{ms} ms）"))
        .map_err(|e| format!("本机测试失败：{e}（{ms} ms）"))
}

#[cfg(test)]
#[path = "http/connection_tests.rs"]
mod connection_tests;

#[cfg(test)]
mod tests {
    use super::super::test_stream::MemStream;
    use super::super::{node, scheduler, Ledger};
    use super::{
        query_stream, selected, serve, valid_accounts, Arc, AtomicBool, Config, Duration, Uuid,
    };
    use serde_json::Value;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::RwLock;
    use std::thread;

    #[test]
    fn cs18_incomplete_headers_obey_total_deadline() {
        let (mut client, mut server) = connection();
        server.write_all(b"HTTP/1.1 200 OK\r\nX: ").unwrap();
        let err = super::read_head(
            &mut client,
            std::time::Instant::now() + Duration::from_millis(40),
        )
        .unwrap_err();
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ));
    }

    fn connection() -> (MemStream, MemStream) {
        let (client, server) = MemStream::pair();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        (client, server)
    }

    pub(super) fn runtime() -> (Arc<super::Runtime>, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(root.path()).unwrap());
        rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3"))
            .unwrap()
            .execute("INSERT INTO allowed_accounts VALUES ('allowed')", [])
            .unwrap();
        let cfg = Config::default();
        (
            Arc::new(super::Runtime {
                receipts: Arc::default(),
                local_publication: std::sync::Mutex::default(),
                root: root.path().to_owned(),
                catalog: RwLock::new(Arc::new(super::Catalog::default().updated(&cfg))),
                config: RwLock::new(cfg.clone()),
                node: Arc::new(node::Node::new(
                    Uuid::new_v4(),
                    ledger.clone(),
                    cfg,
                    crate::service_exit::Intake::default(),
                )),
                pool: scheduler::Pool::new(ledger.clone()),
                ledger,
                stopped: AtomicBool::new(false),
            }),
            root,
        )
    }

    fn assert_error(mut client: impl Read, status: &str, code: &str) {
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            headers.split_ascii_whitespace().nth(1),
            Some(status),
            "{response}"
        );
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["error"]["code"], code);
    }

    #[test]
    fn early_rejections_deliver_json_while_body_is_in_flight() {
        let (rt, _root) = runtime();
        let worker = |server, rt| {
            thread::spawn(move || serve(server, rt, Arc::new(AtomicBool::new(false)), "127.0.0.1"))
        };

        let segment = [b'x'; 16 * 1024];
        let oversized = 8 * 1024 * 1024 + 1;
        let chat = "/v1/chat/completions";
        let large = 256 * 1024;
        let allowed = "Authorization: Bearer allowed\r\n";
        for (path, headers, size, status, code) in [
            (
                chat,
                "Transfer-Encoding: chunked\r\n",
                large,
                "400",
                "invalid_request",
            ),
            (chat, "", large, "401", "invalid_api_key"),
            (
                chat,
                "Authorization: Bearer invalid.id\r\n",
                large,
                "401",
                "invalid_api_key",
            ),
            (
                chat,
                "Authorization: Bearer unlisted\r\n",
                large,
                "403",
                "account_not_allowed",
            ),
            ("/v1/missing", allowed, large, "404", "not_found"),
            (chat, allowed, oversized, "413", "request_too_large"),
        ] {
            let (mut client, server) = connection();
            write!(
                client,
                "POST {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: {size}\r\n\r\n"
            )
            .unwrap();
            // 在服务端读请求头前，确保已有超过一次读取的请求体留在套接字里。
            client.write_all(&segment).unwrap();
            let worker = worker(server, rt.clone());
            let mut remaining = size - segment.len();
            while remaining > 0 {
                let count = remaining.min(segment.len());
                client.write_all(&segment[..count]).unwrap();
                remaining -= count;
            }
            client.shutdown_write().unwrap();
            assert_error(client, status, code);
            worker.join().unwrap().unwrap();
        }

        let (mut client, server) = connection();
        let rejected = worker(server, rt.clone());
        write!(
            client,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer allowed\r\nContent-Length: {oversized}\r\nExpect: 100-continue\r\n\r\n"
        )
        .unwrap();
        // 等待 100 的客户端不会上传被拒绝的请求体，也不先关闭发送端。
        assert_error(client, "413", "request_too_large");
        rejected.join().unwrap().unwrap();

        let (client, server) = connection();
        let accepted = worker(server, rt);
        let mut client = BufReader::new(client);
        client.get_mut().write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer allowed\r\nContent-Length: 1\r\nExpect: 100-Continue\r\n\r\n"
        ).unwrap();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "\r\n");
        client.get_mut().write_all(b"x").unwrap();
        assert_error(client, "400", "invalid_request");
        accepted.join().unwrap().unwrap();
    }

    #[test]
    fn paused_intake_rejects_chat_until_cancelled() {
        use jchtools_foundation::app_exit::Phase;
        let (rt, _root) = runtime();
        assert!(rt.node.intake.phase(Phase::Prepare).is_empty());
        let (mut client, server) = connection();
        let served = rt.clone();
        let worker = thread::spawn(move || {
            serve(
                server,
                served,
                Arc::new(AtomicBool::new(false)),
                "127.0.0.1",
            )
        });
        write!(
            client,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer allowed\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        assert_error(client, "503", "service_unavailable");
        worker.join().unwrap().unwrap();

        let _ = rt.node.intake.phase(Phase::Cancel);
        let (mut client, server) = connection();
        let worker =
            thread::spawn(move || serve(server, rt, Arc::new(AtomicBool::new(false)), "127.0.0.1"));
        write!(
            client,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer allowed\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        assert_error(client, "400", "invalid_request");
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn query_stream_parses_response_and_rejects_bad_framing() {
        use super::super::Fault;
        fn exchange(response: &str, close: bool) -> Result<Value, Fault> {
            let (client, mut server) = MemStream::pair();
            server.write_all(response.as_bytes()).unwrap();
            if close {
                drop(server);
                query_stream(&Config::default(), "health", client, &|| false)
            } else {
                let result = query_stream(&Config::default(), "health", client, &|| false);
                drop(server);
                result
            }
        }
        let body = r#"{"status":"ok"}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(exchange(&ok, false).unwrap()["status"], "ok");
        assert_eq!(
            exchange("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n", false),
            Err(Fault::Offline)
        );
        assert_eq!(
            exchange("HTTP/1.1 200 OK\r\n\r\n{}", false),
            Err(Fault::Broken)
        );
        assert_eq!(exchange("garbage\r\n\r\n", false), Err(Fault::Broken));
        assert_eq!(
            exchange("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc", true),
            Err(Fault::Broken)
        );
    }

    #[test]
    fn selected_model_and_account_validation() {
        let mut cfg = Config::default();
        assert_eq!(selected(&cfg), cfg.model);
        cfg.selected_model = "other".into();
        assert_eq!(selected(&cfg), "other");
        assert_eq!(
            valid_accounts(vec!["demo_1".into()]).unwrap(),
            ["demo_1".to_owned()]
        );
        assert!(valid_accounts(vec!["bad name".into()]).is_err());
    }
}
