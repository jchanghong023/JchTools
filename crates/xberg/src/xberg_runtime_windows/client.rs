use super::background::{background_allowed, maintenance_peer, pipe_name};
use super::deadline::{check_budget, with_interruptible_io, IoDeadline};
use super::message::{read_json, write_json, write_json_checked};
use super::{BROKER_PROTOCOL, QUERY_TIMEOUT};
use jchtools_foundation::logging;
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(super) fn connect(start: bool, deadline: Instant) -> Result<File, String> {
    connect_with(start, deadline, pipe_name, |name, start, deadline| {
        connect_pipe(name, start, deadline, &verify_peer, &background_allowed)
    })
}

fn connect_with<T>(
    start: bool,
    deadline: Instant,
    name: impl FnOnce() -> Result<String, String>,
    connect: impl FnOnce(&str, bool, Instant) -> (Result<T, String>, u64, Option<i32>),
) -> Result<T, String> {
    let started = Instant::now();
    let _scope =
        tracing::info_span!("broker_connect", request_id = %logging::new_operation_id()).entered();
    tracing::info!(
        event = "xberg_broker_connect_started",
        allow_start = start,
        "开始连接共享代理"
    );
    let (result, attempt, last_error_code) = match name() {
        Ok(name) => connect(&name, start, deadline),
        Err(error) => (Err(error), 0, None),
    };
    if result.is_ok() {
        tracing::info!(
            event = "xberg_broker_connect_completed",
            attempt,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理连接完成"
        );
    } else {
        tracing::warn!(
            event = "xberg_broker_connect_failed",
            stage = "connect",
            attempt,
            error_code = last_error_code,
            elapsed_ms = logging::elapsed_ms(started),
            timed_out = Instant::now() >= deadline,
            "共享代理连接失败"
        );
    }
    result
}

pub(super) fn connect_pipe(
    name: &str,
    start: bool,
    deadline: Instant,
    verify_peer: &dyn Fn(File) -> Result<File, String>,
    allow_start: &dyn Fn() -> Result<(), String>,
) -> (Result<File, String>, u64, Option<i32>) {
    connect_pipe_with(
        name,
        start,
        deadline,
        || OpenOptions::new().read(true).write(true).open(name),
        verify_peer,
        allow_start,
        || Ok(Instant::now()),
        std::thread::sleep,
    )
}

fn connect_for_request(deadline: Instant, cancel: &AtomicBool) -> Result<File, String> {
    connect_with(true, deadline, pipe_name, |name, start, deadline| {
        connect_pipe_with(
            name,
            start,
            deadline,
            || OpenOptions::new().read(true).write(true).open(name),
            verify_peer,
            background_allowed,
            || {
                check_cancel(cancel)?;
                Ok(Instant::now())
            },
            std::thread::sleep,
        )
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("请求已取消".into())
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn connect_pipe_with<T>(
    name: &str,
    start: bool,
    deadline: Instant,
    mut open: impl FnMut() -> std::io::Result<T>,
    verify_peer: impl FnOnce(T) -> Result<T, String>,
    allow_start: impl FnOnce() -> Result<(), String>,
    now: impl Fn() -> Result<Instant, String>,
    wait: impl Fn(Duration),
) -> (Result<T, String>, u64, Option<i32>) {
    let mut last_error_code = None;
    let mut attempt = 0u64;
    let result = (|| {
        tracing::debug!(event = "xberg_broker_pipe_selected", pipe = %name, allow_start = start, "选择共享代理管道");
        if now()? >= deadline {
            return Err("共享 Xberg 代理连接期限已到".into());
        }
        attempt += 1;
        tracing::debug!(
            event = "xberg_broker_connect_attempt_started",
            attempt, pipe = %name, "开始连接代理管道"
        );
        match open() {
            Ok(pipe) => {
                tracing::debug!(
                    event = "xberg_broker_connect_attempt_completed",
                    attempt,
                    "代理管道连接成功"
                );
                return verify_peer(pipe);
            }
            Err(error) => {
                last_error_code = error.raw_os_error();
                if matches!(last_error_code, Some(2 | 231)) {
                    tracing::debug!(
                        event = "xberg_broker_pipe_pending",
                        attempt,
                        error_code = last_error_code,
                        "代理管道尚未就绪"
                    );
                } else {
                    tracing::warn!(
                        event = "xberg_broker_connect_attempt_failed",
                        attempt,
                        error_code = last_error_code,
                        "代理管道连接失败"
                    );
                }
            }
        }
        if start {
            now()?;
            allow_start()?;
        }
        // 等待已获用户入口授权的统一后台；推理请求无权另起代理或托盘。
        let deadline = if start {
            deadline.min(now()? + Duration::from_secs(10))
        } else {
            deadline
        };
        loop {
            if now()? >= deadline {
                return Err("共享 Xberg 代理连接超时".into());
            }
            attempt = attempt.saturating_add(1);
            tracing::debug!(
                event = "xberg_broker_connect_attempt_started",
                attempt, pipe = %name, "开始连接代理管道"
            );
            match open() {
                Ok(pipe) => {
                    tracing::debug!(
                        event = "xberg_broker_connect_attempt_completed",
                        attempt,
                        "代理管道连接成功"
                    );
                    return verify_peer(pipe);
                }
                Err(error) => {
                    last_error_code = error.raw_os_error();
                    if matches!(last_error_code, Some(2 | 231)) {
                        tracing::debug!(
                            event = "xberg_broker_pipe_pending",
                            attempt,
                            error_code = last_error_code,
                            "代理管道尚未就绪"
                        );
                    } else {
                        tracing::warn!(
                            event = "xberg_broker_connect_attempt_failed",
                            attempt,
                            error_code = last_error_code,
                            "代理管道连接失败"
                        );
                    }
                }
            }
            tracing::debug!(
                event = "xberg_broker_connect_retry",
                attempt,
                "共享代理尚未可连接，继续既有轮询"
            );
            let remaining = deadline.saturating_duration_since(now()?);
            if remaining.is_zero() {
                return Err("共享 Xberg 代理连接超时".into());
            }
            wait(Duration::from_millis(20).min(remaining));
        }
    })();
    (result, attempt, last_error_code)
}

pub(super) fn verify_peer(pipe: File) -> Result<File, String> {
    verify_peer_in(pipe, pipe_server_pid, |pid| maintenance_peer(pid, false))
}

fn verify_peer_in<T, Peer>(
    pipe: T,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    qualify: impl FnOnce(u32) -> Option<Peer>,
) -> Result<T, String> {
    server_pid(&pipe)
        .and_then(qualify)
        .ok_or("不能复用其他安装或会话的共享 Xberg")?;
    Ok(pipe)
}

fn connect_cli(deadline: Instant, cancel: &AtomicBool) -> Result<File, String> {
    connect_cli_with(
        deadline,
        cancel,
        pipe_name,
        |name| OpenOptions::new().read(true).write(true).open(name),
        verify_peer,
        std::thread::sleep,
    )
}

fn connect_cli_with<P>(
    deadline: Instant,
    cancel: &AtomicBool,
    name: impl FnOnce() -> Result<String, String>,
    mut open: impl FnMut(&str) -> std::io::Result<P>,
    qualify: impl FnOnce(P) -> Result<P, String>,
    wait: impl Fn(Duration),
) -> Result<P, String> {
    check_budget(deadline, cancel)?;
    let pipe = connect_with(false, deadline, name, |name, start, deadline| {
        connect_pipe_with(
            name,
            start,
            deadline,
            || open(name),
            qualify,
            background_allowed,
            || {
                check_cancel(cancel)?;
                Ok(Instant::now())
            },
            wait,
        )
    });
    check_budget(deadline, cancel)?;
    pipe
}

trait CliTransport {
    type Pipe: Read + Write;

    fn connect(&self, deadline: Instant, cancel: &AtomicBool) -> Result<Self::Pipe, String>;
    fn interruptible<T>(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
        run: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String>;
}

struct WindowsCli;

impl CliTransport for WindowsCli {
    type Pipe = File;

    fn connect(&self, deadline: Instant, cancel: &AtomicBool) -> Result<File, String> {
        connect_cli(deadline, cancel)
    }

    fn interruptible<T>(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
        run: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        with_interruptible_io(deadline, cancel, run)
    }
}

pub(crate) fn startup_lease_cancellable(
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<File, String> {
    startup_lease_on(&WindowsCli, timeout, cancel)
}

fn startup_lease_on<I: CliTransport>(
    io: &I,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<I::Pipe, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("共享后台租约期限无效")?;
    let mut pipe = io.connect(deadline, cancel)?;
    io.interruptible(deadline, cancel, || acquire_lease(&mut pipe))?;
    Ok(pipe)
}

fn acquire_lease(pipe: &mut (impl Read + Write)) -> Result<(), String> {
    let id = json!(logging::new_operation_id());
    write_json(pipe, &json!({"request":{"id":id,"command":"broker-lease"}}))?;
    read_broker_terminal(&mut BufReader::new(pipe), &id, None, None)
        .and_then(super::checked)
        .map(|_| ())
}

pub(super) fn pipe_server_pid(pipe: &File) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: File 持有有效客户端管道句柄，pid 是有效输出指针；查询不改变通信状态。
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
            pipe.as_raw_handle().cast(),
            &raw mut pid,
        )
    };
    (ok != 0).then_some(pid)
}

pub(super) fn observe_process(pid: u32) -> std::io::Result<File> {
    // SAFETY: 只请求 SYNCHRONIZE；持有句柄观察原进程，不依靠后续 PID 查询。
    let handle = unsafe { windows_sys::Win32::System::Threading::OpenProcess(0x0010_0000, 0, pid) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: 将新打开的有效进程句柄交给 File 独占。
    Ok(unsafe { File::from_raw_handle(handle.cast()) })
}

pub(super) fn process_exited(process: &File) -> bool {
    // SAFETY: process 持有进程句柄；只读取状态，不终止进程。
    (unsafe {
        windows_sys::Win32::System::Threading::WaitForSingleObject(
            process.as_raw_handle().cast(),
            0,
        )
    }) == 0
}

/// XB-08/T-23：登记确认只属于原请求；它不代替终态，也不改变引擎的一行响应协议。
pub(super) fn submission_acknowledgement(request: &Value, engine_pid: u32) -> Value {
    json!({
        "id": request["id"],
        "ok": true,
        "jchtools_request_submitted": true,
        "jchtools_xberg_pid": engine_pid,
        "jchtools_broker_pid": std::process::id(),
        "jchtools_broker_protocol": BROKER_PROTOCOL
    })
}

pub(super) fn read_broker_terminal(
    reader: &mut impl BufRead,
    request_id: &Value,
    submitted: Option<&AtomicBool>,
    mut terminal_deadline: Option<&mut Option<IoDeadline>>,
) -> Result<Value, String> {
    let mut acknowledged = false;
    loop {
        let response = read_json(reader)?;
        if response["jchtools_broker_protocol"] != BROKER_PROTOCOL {
            return Err(
                "常驻 Xberg 代理协议不兼容，请结束旧版本会话后重试；未启动第二个引擎".into(),
            );
        }
        if &response["id"] != request_id {
            return Err("共享 Xberg 响应 ID 不匹配".into());
        }
        if response["jchtools_request_submitted"] != true {
            return Ok(response);
        }
        let state = submitted.ok_or("共享 Xberg 返回了未请求的登记确认")?;
        if acknowledged || response["ok"] != true {
            return Err("共享 Xberg 请求登记确认异常".into());
        }
        acknowledged = true;
        if let Some(deadline) = terminal_deadline.as_mut() {
            // 先撤销同步读看门狗，再发布可取消登记，避免期限与确认交错。
            drop(deadline.take());
        }
        state.store(true, Ordering::Release);
        tracing::debug!(
            event = "xberg_request_submission_confirmed",
            engine_pid = response["jchtools_xberg_pid"].as_u64(),
            "原请求已登记并排队，可以发送请求级取消"
        );
    }
}

pub(super) fn exchange(pipe: File, envelope: &Value, timeout: Duration) -> Result<Value, String> {
    exchange_with_submission(pipe, envelope, timeout, None, || Ok(()))
}

trait BrokerEnvelope: serde::Serialize {
    fn request_id(&self) -> &Value;
}

impl BrokerEnvelope for Value {
    fn request_id(&self) -> &Value {
        &self["request"]["id"]
    }
}

impl BrokerEnvelope for RequestEnvelope<'_> {
    fn request_id(&self) -> &Value {
        &self.request["id"]
    }
}

fn exchange_with_submission(
    pipe: File,
    envelope: &impl BrokerEnvelope,
    timeout: Duration,
    submitted: Option<&AtomicBool>,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    let peer_pid = pipe_server_pid(&pipe);
    exchange_stream(
        pipe,
        peer_pid,
        envelope,
        timeout,
        submitted,
        IoDeadline::new,
        before_write,
    )
}

fn exchange_stream(
    mut pipe: impl Read + Write,
    peer_pid: Option<u32>,
    envelope: &impl BrokerEnvelope,
    timeout: Duration,
    submitted: Option<&AtomicBool>,
    deadline: impl FnOnce(Duration) -> Result<IoDeadline, String>,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    let started = Instant::now();
    let mut stage = "io_deadline";
    let request_id = super::diagnostic_id(envelope.request_id().as_str());
    tracing::debug!(
        event = "xberg_exchange_started",
        request_id,
        attempt = 1,
        peer_pid,
        "共享代理消息交换开始"
    );
    let result = (|| {
        // 不可中断调用可能超过请求期限。写入及登记有界，登记后等原终态。
        let mut deadline = Some(deadline(timeout)?);
        stage = "write";
        write_json_checked(&mut pipe, envelope, before_write)?;
        tracing::debug!(
            event = "xberg_request_sent",
            request_id,
            peer_pid,
            "共享代理请求消息已发送"
        );
        stage = "read_and_protocol";
        let response = read_broker_terminal(
            &mut BufReader::new(pipe),
            envelope.request_id(),
            submitted,
            submitted.is_some().then_some(&mut deadline),
        )?;
        tracing::debug!(
            event = "xberg_response_received",
            request_id,
            attempt = 1,
            peer_pid,
            broker_pid = response["jchtools_broker_pid"].as_u64(),
            engine_pid = response["jchtools_xberg_pid"].as_u64(),
            "共享代理响应已接收并验证"
        );
        Ok(response)
    })();
    if result.is_err() {
        tracing::warn!(
            event = "xberg_exchange_failed",
            request_id,
            attempt = 1,
            peer_pid,
            stage,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理消息交换失败"
        );
    }
    result
}

pub(super) fn log_response(
    side: &'static str,
    command: &'static str,
    response: &Value,
    started: Instant,
    peer_pid: Option<u32>,
) {
    let elapsed_ms = logging::elapsed_ms(started);
    let request_id = super::diagnostic_id(response["id"].as_str());
    let broker_pid = response["jchtools_broker_pid"].as_u64();
    let engine_pid = response["jchtools_xberg_pid"].as_u64();
    let accepted = response["accepted"].as_bool();
    let error_code = response["error_code"]
        .as_i64()
        .or_else(|| response["code"].as_i64());
    if response["ok"] != true {
        tracing::warn!(
            event = "xberg_response_failed",
            side,
            request_id,
            attempt = 1,
            command,
            stage = "remote",
            error_kind = super::diagnostic_error_kind(response),
            error_code,
            peer_pid,
            broker_pid,
            engine_pid,
            elapsed_ms,
            "共享引擎返回失败结果，通信成功不代表业务成功"
        );
    } else if command == "keepalive" {
        tracing::debug!(
            event = "xberg_response_completed",
            side,
            request_id,
            attempt = 1,
            command,
            peer_pid,
            broker_pid,
            engine_pid,
            elapsed_ms,
            "共享引擎保活完成"
        );
    } else {
        tracing::info!(
            event = "xberg_response_completed",
            side,
            request_id,
            attempt = 1,
            command,
            peer_pid,
            broker_pid,
            engine_pid,
            accepted,
            elapsed_ms,
            page_count = response["document"]["pages"].as_array().map(Vec::len),
            content_bytes = response["document"]["content"].as_str().map(str::len),
            markdown_bytes = response["markdown"].as_str().map(str::len),
            running = response["running"].as_bool(),
            active = response["active"].as_u64(),
            stopping = response["stopping"].as_bool(),
            "共享引擎响应完成"
        );
    }
}

pub(crate) fn request(
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
) -> Result<Value, String> {
    request_with(
        root,
        value,
        timeout,
        cancel,
        parent_operation_id,
        request_via_broker,
    )
}

pub(crate) fn request_cli(
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
) -> Result<Value, String> {
    request_cli_on(&WindowsCli, root, value, timeout, cancel, parent_operation_id)
}

#[derive(serde::Serialize)]
struct RequestEnvelope<'a> {
    runtime_dir: &'a Path,
    request: &'a Value,
    acknowledge_submission: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cancel_on_disconnect: bool,
    diagnostic: RequestDiagnostic<'a>,
}

#[derive(serde::Serialize)]
struct RequestDiagnostic<'a> {
    parent_operation_id: &'a str,
    caller_pid: u32,
}

fn request_cli_on(
    io: &impl CliTransport,
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
) -> Result<Value, String> {
    request_with(root, value, timeout, cancel, parent_operation_id, |root, value, timeout, cancel, parent| {
        let (deadline, root) = preflight_deadline_and_root(root, timeout)?;
        let pipe = io.connect(deadline, cancel)?;
        io.interruptible(deadline, cancel, || {
            exchange_cli(pipe, &root, value, parent, || check_budget(deadline, cancel))
        })
    })
}

fn exchange_cli(
    mut pipe: impl Read + Write,
    root: &Path,
    request: &Value,
    parent_operation_id: &str,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    let snapshot = request["command"] == "ocr_snapshot";
    let submitted = AtomicBool::new(false);
    write_json_checked(
        &mut pipe,
        &RequestEnvelope {
            runtime_dir: root,
            request,
            acknowledge_submission: snapshot,
            cancel_on_disconnect: snapshot,
            diagnostic: RequestDiagnostic {
                parent_operation_id,
                caller_pid: std::process::id(),
            },
        },
        before_write,
    )?;
    read_broker_terminal(
        &mut BufReader::new(pipe),
        &request["id"],
        snapshot.then_some(&submitted),
        None,
    )
}

fn request_with(
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
    run: impl FnOnce(&Path, &Value, Duration, &AtomicBool, &str) -> Result<Value, String>,
) -> Result<Value, String> {
    let started = Instant::now();
    let id = value["id"].as_str().unwrap_or_default();
    let span = logging::operation_span_with_id("xberg_runtime", "broker_request", id);
    let _entered = span.enter();
    let command = super::diagnostic_command(value["command"].as_str());
    if command == "keepalive" {
        tracing::debug!(
            event = "xberg_client_request_started",
            attempt = 1,
            parent_operation_id,
            request_id = id,
            command,
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "客户端提交共享引擎请求"
        );
    } else {
        tracing::info!(
            event = "xberg_client_request_started",
            attempt = 1,
            parent_operation_id,
            request_id = id,
            command,
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "客户端提交共享引擎请求"
        );
    }
    let result = run(root, value, timeout, cancel, parent_operation_id);
    if let Ok(response) = &result {
        log_response("client", command, response, started, None);
    } else {
        tracing::warn!(
            event = "xberg_client_request_failed",
            stage = "transport_or_cancel",
            request_id = id,
            parent_operation_id,
            attempt = 1,
            command,
            elapsed_ms = logging::elapsed_ms(started),
            "共享引擎客户端请求失败"
        );
    }
    result
}

/// 原连接异常时只查询同一代理的原请求登记；不以取消 ACK 或模型 Ready 代替终态。
fn wait_original_terminal_after_disconnect<I: RequestIo>(
    io: &I,
    broker: &I::Process,
    broker_pid: u32,
    target_id: &Value,
) {
    let timeout = Duration::from_secs(1);
    wait_for_disconnected_request(
        || io.exited(broker),
        || {
            io.connect(false, io.now() + timeout).and_then(|pipe| {
                if io.server_pid(&pipe) != Some(broker_pid) {
                    return Err("原代理已不可连接，仍等待其退出".into());
                }
                io.exchange(pipe, &json!({"request":{
                    "id":logging::new_operation_id(), "command":"broker-state", "target_id":target_id,
                }}), timeout, None)
            })
        },
        || io.pause(Duration::from_millis(100)),
    );
}

fn wait_for_disconnected_request(
    mut broker_exited: impl FnMut() -> bool,
    mut query_original: impl FnMut() -> Result<Value, String>,
    mut wait: impl FnMut(),
) {
    loop {
        if broker_exited() {
            return;
        }
        let response = query_original();
        if response
            .is_ok_and(|response| response["ok"] == true && response["original_pending"] == false)
        {
            return;
        }
        wait();
    }
}

/// 提交前预检：三段期限检查（零期限、交换期限溢出、Instant 转换溢出）与
/// 根目录规范化。返回连接期限与规范化后的根目录，供原请求信封与取消信封共用。
/// 交换期限依赖连接后的 remaining，仍由 request_via_broker 主流程计算。
pub(super) fn preflight_deadline_and_root(
    root: &Path,
    timeout: Duration,
) -> Result<(Instant, PathBuf), String> {
    preflight_on(root, timeout, Instant::now())
}

fn preflight_on(
    root: &Path,
    timeout: Duration,
    started: Instant,
) -> Result<(Instant, PathBuf), String> {
    if timeout.is_zero() {
        tracing::warn!(
            event = "xberg_client_preflight_failed",
            stage = "timeout_budget",
            timed_out = true,
            "共享请求期限已到，未启动代理"
        );
        return Err("共享 Xberg 请求期限已到".into());
    }
    let _exchange_extra = timeout.checked_add(QUERY_TIMEOUT).ok_or_else(|| {
        tracing::warn!(
            event = "xberg_client_preflight_failed",
            stage = "timeout_range",
            "共享请求期限过大，未启动代理"
        );
        "Xberg 请求期限过大，未启动共享代理"
    })?;
    let deadline = started.checked_add(timeout).ok_or_else(|| {
        tracing::warn!(
            event = "xberg_client_preflight_failed",
            stage = "deadline_range",
            "共享请求期限无法转换，未启动代理"
        );
        "Xberg 请求期限过大，未启动共享代理"
    })?;
    let root = std::fs::canonicalize(root).map_err(|e| {
        tracing::warn!(
            event = "xberg_client_preflight_failed",
            stage = "runtime_directory",
            error_code = e.raw_os_error(),
            "共享引擎目录不可读，未提交请求"
        );
        format!("Xberg 目录不可读：{e}")
    })?;
    Ok((deadline, root))
}

/// 超过取消接口期限时的诊断原因；这里只记录仍在等待，不判定原请求结束。
pub(super) fn cancellation_deadline_reason(
    timed_out: bool,
    cancel_pending: bool,
    cancel_failed: bool,
) -> String {
    if cancel_pending {
        if timed_out {
            "Xberg 请求超时且取消接口未在 1 秒内确认"
        } else {
            "已请求取消但接口未在 1 秒内确认"
        }
    } else if cancel_failed {
        if timed_out {
            "Xberg 请求超时且取消接口失败，原请求未在 1 秒内结束"
        } else {
            "取消接口失败，原请求未在 1 秒内结束"
        }
    } else if timed_out {
        "Xberg 请求超时且取消接口已返回，原请求未在 1 秒内结束"
    } else {
        "已请求取消且接口已返回，原请求未在 1 秒内结束"
    }
    .to_string()
}

/// 收割取消线程结果。harvested=false 表示本轮无收割；harvested=true 时 error
/// 为 None 表示收割到取消成功、Some(error) 表示收割到取消失败并携带错误。
/// 不变量：登记确认后 cancellation_receive 为 Some 时 cancellation_error 必为
/// None，因此收割结果可以直接覆盖调用方的 cancellation_error。
pub(super) fn poll_cancellation(
    receive: &mut Option<mpsc::Receiver<Result<(), String>>>,
) -> (bool, Option<String>) {
    let Some(receiver) = receive.as_ref() else {
        return (false, None);
    };
    match receiver.try_recv() {
        Ok(result) => {
            *receive = None;
            (true, result.err())
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            tracing::warn!(
                event = "xberg_cancel_failed",
                stage = "cancel_thread",
                "请求级取消接口线程提前退出"
            );
            *receive = None;
            (true, Some("取消接口线程退出".into()))
        }
        Err(mpsc::TryRecvError::Empty) => (false, None),
    }
}

/// 构造请求级取消信封并派生独立取消线程，返回 1 秒强截止期限与结果接收端。
/// 期限溢出（「取消接口期限无效」）经返回的 Result 传播给主循环，不能吞掉。
fn spawn_cancellation<I: RequestIo>(
    io: I,
    root: &Path,
    value: &Value,
    target_id: &str,
    cancel_id: &str,
) -> Result<Cancellation, String> {
    let cancellation = json!({"runtime_dir":root,"request":{"id":cancel_id,"command":"cancel","target_id":value["id"]},"diagnostic":{"parent_operation_id":target_id,"caller_pid":std::process::id()}});
    let io_deadline = io
        .now()
        .checked_add(Duration::from_secs(1))
        .ok_or("取消接口期限无效")?;
    let (cancel_send, cancel_receive) = mpsc::channel();
    let span = logging::operation_span_with_id("xberg_runtime", "cancel", cancel_id);
    std::thread::spawn(move || {
        let _entered = span.enter();
        let result = send_cancellation(&io, &cancellation, io_deadline);
        if cancel_send.send(result).is_err() {
            tracing::warn!(
                event = "xberg_cancel_delivery_failed",
                stage = "caller_left",
                "取消接口已返回，但原请求等待端已离开"
            );
        }
    });
    Ok((io_deadline, cancel_receive))
}

fn send_cancellation(
    io: &impl RequestIo,
    cancellation: &Value,
    deadline: Instant,
) -> Result<(), String> {
    let started = Instant::now();
    let result = io
        .connect(false, deadline)
        .and_then(|pipe| {
            let remaining = deadline.saturating_duration_since(io.now());
            if remaining.is_zero() {
                return Err("取消接口期限已到".into());
            }
            io.exchange(pipe, cancellation, remaining, None)
        })
        .and_then(|response| {
            log_response("cancel", "cancel", &response, started, None);
            super::checked(response)
        })
        .map(|response| {
            tracing::info!(
                event = "xberg_cancel_completed",
                accepted = response["accepted"].as_bool(),
                elapsed_ms = logging::elapsed_ms(started),
                "请求级取消接口返回，仍等待原请求终态"
            );
        });
    if result.is_err() {
        tracing::warn!(
            event = "xberg_cancel_failed",
            stage = "cancel_exchange",
            elapsed_ms = logging::elapsed_ms(started),
            "请求级取消接口失败，原任务仍由代理管理"
        );
    }
    result
}

/// 请求编排隔离管道、进程观测和单调时钟，不替代协议或请求状态机。
trait RequestIo: Clone + Send + Sync + 'static {
    type Pipe: Send + 'static;
    type Process: Send + Sync + 'static;

    fn connect(&self, start: bool, deadline: Instant) -> Result<Self::Pipe, String>;
    fn connect_request(&self, deadline: Instant, cancel: &AtomicBool) -> Result<Self::Pipe, String> {
        check_cancel(cancel)?;
        self.connect(true, deadline)
    }
    fn server_pid(&self, pipe: &Self::Pipe) -> Option<u32>;
    fn observe_exit(&self, pid: u32) -> Option<Self::Process>;
    fn exited(&self, process: &Self::Process) -> bool;
    fn exchange(
        &self,
        pipe: Self::Pipe,
        envelope: &Value,
        timeout: Duration,
        submitted: Option<&AtomicBool>,
    ) -> Result<Value, String>;

    fn exchange_request(
        &self,
        pipe: Self::Pipe,
        envelope: &RequestEnvelope<'_>,
        timeout: Duration,
        submitted: Option<&AtomicBool>,
        before_write: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String>;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Clone, Copy)]
struct WindowsRequestIo;

impl RequestIo for WindowsRequestIo {
    type Pipe = File;
    type Process = File;

    fn connect(&self, start: bool, deadline: Instant) -> Result<File, String> {
        connect(start, deadline)
    }

    fn connect_request(&self, deadline: Instant, cancel: &AtomicBool) -> Result<File, String> {
        connect_for_request(deadline, cancel)
    }

    fn server_pid(&self, pipe: &File) -> Option<u32> {
        pipe_server_pid(pipe)
    }

    fn observe_exit(&self, pid: u32) -> Option<File> {
        observe_process(pid).ok()
    }

    fn exited(&self, process: &File) -> bool {
        process_exited(process)
    }

    fn exchange(
        &self,
        pipe: File,
        envelope: &Value,
        timeout: Duration,
        submitted: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        exchange_with_submission(pipe, envelope, timeout, submitted, || Ok(()))
    }

    fn exchange_request(
        &self,
        pipe: File,
        envelope: &RequestEnvelope<'_>,
        timeout: Duration,
        submitted: Option<&AtomicBool>,
        before_write: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String> {
        exchange_with_submission(pipe, envelope, timeout, submitted, before_write)
    }
}

pub(super) fn request_via_broker(
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
) -> Result<Value, String> {
    request_on(
        WindowsRequestIo,
        root,
        value,
        timeout,
        cancel,
        parent_operation_id,
    )
}

fn request_on<I: RequestIo>(
    io: I,
    root: &Path,
    value: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
    parent_operation_id: &str,
) -> Result<Value, String> {
    check_cancel(cancel)?;
    let (deadline, root) = preflight_deadline_and_root(root, timeout)?;
    let pipe = io.connect_request(deadline, cancel)?;
    check_cancel(cancel)?;
    let snapshot = value["command"] == "ocr_snapshot";
    let document = matches!(value["command"].as_str(), Some("extract" | "transcribe"));
    let acknowledge_submission = snapshot || document;
    let original_broker = if acknowledge_submission {
        let subject = if snapshot { "截图" } else { "转换" };
        let pid = io
            .server_pid(&pipe)
            .ok_or_else(|| format!("无法确认{subject}原代理进程"))?;
        let handle = io
            .observe_exit(pid)
            .ok_or_else(|| format!("无法观察{subject}原代理退出，未提交{subject}"))?;
        Some((handle, pid))
    } else {
        None
    };
    let remaining = deadline.saturating_duration_since(io.now());
    if remaining.is_zero() {
        tracing::warn!(
            event = "xberg_client_preflight_failed",
            stage = "timeout_budget",
            timed_out = true,
            "共享请求连接已耗尽期限，未提交推理"
        );
        return Err("Xberg 请求期限已到，未提交推理".into());
    }
    let exchange_timeout = remaining
        .checked_add(QUERY_TIMEOUT)
        .ok_or("Xberg 请求期限过大，未提交推理")?;
    let envelope = RequestEnvelope {
        runtime_dir: &root,
        request: value,
        acknowledge_submission,
        cancel_on_disconnect: false,
        diagnostic: RequestDiagnostic {
            parent_operation_id,
            caller_pid: std::process::id(),
        },
    };
    let (send, receive) = mpsc::channel();
    let submitted = AtomicBool::new(false);
    let write_started = AtomicBool::new(false);
    let settle_original = || {
        if let Some((broker, pid)) = original_broker.as_ref() {
            tracing::warn!(
                event = "xberg_terminal_transport_lost",
                "原请求终态通信异常，继续等待原请求结束或原代理退出"
            );
            wait_original_terminal_after_disconnect(&io, broker, *pid, &value["id"]);
        }
    };
    let result = std::thread::scope(|scope| {
        let span = tracing::Span::current();
        let io = &io;
        let submitted = &submitted;
        let write_started = &write_started;
        let settle_original = &settle_original;
        let mut reader = Some(scope.spawn(move || {
            let _entered = span.enter();
            let result = io.exchange_request(
                pipe,
                &envelope,
                exchange_timeout,
                acknowledge_submission.then_some(submitted),
                || {
                    check_cancel(cancel)?;
                    if io.now() >= deadline {
                        return Err("Xberg 请求期限已到，未提交推理".into());
                    }
                    write_started.store(true, Ordering::Release);
                    Ok(())
                },
            );
            if submitted.load(Ordering::Acquire)
                && (result.is_err()
                    || (document
                        && result
                            .as_ref()
                            .is_ok_and(|response| response["error_kind"] == "process_exited")))
            {
                settle_original();
            }
            if send.send(result).is_err() {
                tracing::warn!(
                    event = "xberg_client_response_delivery_failed",
                    stage = "caller_left",
                    "共享代理交换已结束，但客户端等待端已离开"
                );
            }
        }));
        RequestWait {
            value,
            cancel,
            submitted,
            deadline,
        }
        .terminal(
            || {
                let result = receive.recv_timeout(Duration::from_millis(10));
                if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
                    if let Some(reader) = reader.take() {
                        let _ = reader.join();
                    }
                }
                result
            },
            || io.now(),
            |target_id, cancel_id| {
                spawn_cancellation((*io).clone(), &root, value, target_id, cancel_id)
            },
            settle_original,
        )
    });
    if document
        && result.is_err()
        && write_started.load(Ordering::Acquire)
        && !submitted.load(Ordering::Acquire)
    {
        // 没收到登记回执，另开连接查询可能越过原请求的登记，不能据此宣称空闲。
        return Ok(json!({"id":value["id"],"ok":false,"error_kind":"terminal_unknown",
            "error":"原转换请求的受理回执未送达，无法确认其安全结束"}));
    }
    result
}

type Cancellation = (Instant, mpsc::Receiver<Result<(), String>>);

struct RequestWait<'a> {
    value: &'a Value,
    cancel: &'a AtomicBool,
    submitted: &'a AtomicBool,
    deadline: Instant,
}

impl RequestWait<'_> {
    fn terminal(
        self,
        mut receive: impl FnMut() -> Result<Result<Value, String>, mpsc::RecvTimeoutError>,
        mut now: impl FnMut() -> Instant,
        mut cancel_request: impl FnMut(&str, &str) -> Result<Cancellation, String>,
        settle_original: impl FnOnce(),
    ) -> Result<Value, String> {
        let Self {
            value,
            cancel,
            submitted,
            deadline: end,
        } = self;
        let mut cancellation_sent = false;
        let mut cancellation_error = None;
        let mut cancellation_io_deadline = None;
        let mut cancellation_retry = None;
        let mut cancellation_receive: Option<mpsc::Receiver<Result<(), String>>> = None;
        let mut timed_out = false;
        loop {
            let (harvested, new_error) = poll_cancellation(&mut cancellation_receive);
            if harvested {
                cancellation_retry = new_error.as_ref().map(|_| now() + Duration::from_secs(1));
                cancellation_error = new_error;
            }
            match receive() {
                Ok(result) => {
                    if cancellation_sent {
                        tracing::info!(
                            event = "xberg_cancel_original_terminal",
                            timed_out,
                            transport_ok = result.is_ok(),
                            "取消后已收到原请求终态"
                        );
                    }
                    return match (result, cancellation_error) {
                        (Err(error), Some(cancel_error)) => Err(format!(
                            "取消接口失败：{cancel_error}；{error}；原请求已结束或原代理已退出"
                        )),
                        (result, _) => result.map(|response| restore_timeout_kind(response, timed_out)),
                    };
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    tracing::warn!(
                        event = "xberg_response_thread_failed",
                        stage = "response_thread",
                        "共享引擎响应线程提前退出"
                    );
                    if submitted.load(Ordering::Acquire) {
                        settle_original();
                    }
                    return Err("共享 Xberg 响应线程退出".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if cancellation_io_deadline.is_some_and(|deadline| now() >= deadline) {
                cancellation_io_deadline = None;
                let reason = cancellation_deadline_reason(
                    timed_out,
                    cancellation_receive.is_some(),
                    cancellation_error.is_some(),
                );
                tracing::warn!(
                    event = "xberg_cancel_original_timeout",
                    timed_out,
                    cancel_pending = cancellation_receive.is_some(),
                    cancel_failed = cancellation_error.is_some(),
                    stage = "original_terminal",
                    reason = %reason,
                    "取消后仍等待原请求结束，场景保持占用"
                );
            }
            // 耗时任务的取消意图可以先到，但独立取消连接不能越过原连接的登记确认。
            // submit 在持有 pending 锁时排入唯一 FIFO，确认后取消必定排在原请求后。
            let initial = !cancellation_sent
                && submitted.load(Ordering::Acquire)
                && (cancel.load(Ordering::Acquire) || now() >= end);
            if initial || cancellation_retry.is_some_and(|retry| now() >= retry) {
                cancellation_retry = None;
                if initial {
                    cancellation_sent = true;
                    timed_out = now() >= end && !cancel.load(Ordering::Acquire);
                }
                let target_id = value["id"].as_str().unwrap_or_default();
                let cancel_id = format!("cancel-{target_id}");
                tracing::info!(event = "xberg_cancel_started", target_request_id = target_id, cancel_request_id = %cancel_id, timed_out, "开始发送请求级取消");
                match cancel_request(target_id, &cancel_id) {
                    Ok((io_deadline, cancel_receive)) => {
                        cancellation_error = None;
                        cancellation_io_deadline = Some(io_deadline);
                        cancellation_receive = Some(cancel_receive);
                    }
                    Err(error) => {
                        cancellation_retry = Some(now() + Duration::from_secs(1));
                        cancellation_error = Some(error);
                    }
                }
                // 接受取消不等于任务结束；继续等待原请求的终态，禁止伪报成功。
            }
        }
    }
}

/// 引擎把主动超时的 cancel 也报 cancelled；原请求终态到达后恢复真正的结束原因。
pub(super) fn restore_timeout_kind(mut response: Value, timed_out: bool) -> Value {
    if timed_out
        && matches!(
            response["error_kind"].as_str(),
            Some("cancelled" | "canceled")
        )
    {
        response["error_kind"] = json!("timeout");
        response["error"] = json!("Xberg 请求已超时");
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    type Reply = Box<dyn FnOnce(&Value, Option<&AtomicBool>) -> Result<Value, String> + Send>;

    struct TestPipe {
        pid: Option<u32>,
        may_start: bool,
        reply: Reply,
    }

    #[derive(Clone)]
    struct InMemoryBroker {
        pipes: Arc<Mutex<VecDeque<TestPipe>>>,
        clock: Arc<Mutex<Instant>>,
        expire_on_connect: bool,
        cancel_on_connect: Option<Arc<AtomicBool>>,
        observe: bool,
    }

    impl InMemoryBroker {
        fn new(pipes: impl IntoIterator<Item = TestPipe>) -> Self {
            Self {
                pipes: Arc::new(Mutex::new(pipes.into_iter().collect())),
                clock: Arc::new(Mutex::new(Instant::now())),
                expire_on_connect: false,
                cancel_on_connect: None,
                observe: true,
            }
        }
    }

    impl RequestIo for InMemoryBroker {
        type Pipe = TestPipe;
        type Process = u32;

        fn connect(&self, start: bool, deadline: Instant) -> Result<TestPipe, String> {
            let pipe = self
                .pipes
                .lock()
                .unwrap()
                .pop_front()
                .ok_or("unexpected connection")?;
            assert_eq!(start, pipe.may_start, "查询和取消不得尝试启动额外后台");
            if self.expire_on_connect {
                *self.clock.lock().unwrap() = deadline;
            }
            if let Some(cancel) = &self.cancel_on_connect {
                cancel.store(true, Ordering::Release);
            }
            Ok(pipe)
        }

        fn server_pid(&self, pipe: &TestPipe) -> Option<u32> {
            pipe.pid
        }

        fn observe_exit(&self, pid: u32) -> Option<u32> {
            self.observe.then_some(pid)
        }

        fn exited(&self, _process: &u32) -> bool {
            false
        }

        fn exchange(
            &self,
            pipe: TestPipe,
            envelope: &Value,
            _timeout: Duration,
            submitted: Option<&AtomicBool>,
        ) -> Result<Value, String> {
            (pipe.reply)(envelope, submitted)
        }

        fn exchange_request(
            &self,
            pipe: TestPipe,
            envelope: &RequestEnvelope<'_>,
            timeout: Duration,
            submitted: Option<&AtomicBool>,
            before_write: impl FnOnce() -> Result<(), String>,
        ) -> Result<Value, String> {
            let frame = serde_json::to_value(envelope).unwrap();
            before_write()?;
            self.exchange(pipe, &frame, timeout, submitted)
        }

        fn now(&self) -> Instant {
            *self.clock.lock().unwrap()
        }

        fn pause(&self, _: Duration) {
            assert!(
                !self.pipes.lock().unwrap().is_empty(),
                "原代理终态应结束轮询"
            );
        }
    }

    fn pipe(
        may_start: bool,
        pid: Option<u32>,
        reply: impl FnOnce(&Value, Option<&AtomicBool>) -> Result<Value, String> + Send + 'static,
    ) -> TestPipe {
        TestPipe {
            pid,
            may_start,
            reply: Box::new(reply),
        }
    }

    fn broker_frame(request: &Value, mut response: Value) -> Vec<u8> {
        response["id"] = request["id"].clone();
        response["jchtools_broker_protocol"] = json!(BROKER_PROTOCOL);
        let mut bytes = Vec::new();
        write_json(&mut bytes, &response).unwrap();
        bytes
    }

    #[test]
    fn connection_retries_transient_pipe_errors_then_verifies_the_reachable_peer() {
        let mut opens = [Err(std::io::Error::from_raw_os_error(231)), Ok("pipe")].into_iter();
        let timeout = Instant::now() + Duration::from_secs(1);
        let result = connect_with(
            true,
            timeout,
            || Ok("synthetic".into()),
            |name, start, deadline| {
                connect_pipe_with(
                    name,
                    start,
                    deadline,
                    || opens.next().expect("不可多开连接"),
                    |_| Err("other installation".into()),
                    || Ok(()),
                    || Ok(timeout - Duration::from_millis(50)),
                    |_| panic!("代理出现后无需等待"),
                )
            },
        );
        assert_eq!(result.unwrap_err(), "other installation");

        let mut opens = [Err(std::io::Error::from_raw_os_error(2)), Ok("local peer")].into_iter();
        let result = connect_with(
            false,
            timeout,
            || Ok("synthetic".into()),
            |name, start, deadline| {
                connect_pipe_with(
                    name,
                    start,
                    deadline,
                    || opens.next().expect("不可多开连接"),
                    Ok,
                    || panic!("只读调用不能通过启动闸门"),
                    || Ok(timeout - Duration::from_millis(50)),
                    |_| panic!("无需继续等待"),
                )
            },
        );
        assert_eq!(result.unwrap(), "local peer");
        let missing_session = connect_with::<()>(
            false,
            timeout,
            || Err("无法查询 Windows 登录会话".into()),
            |_, _, _| panic!("不知道登录会话时不能连接"),
        );
        assert!(missing_session.unwrap_err().contains("登录会话"));
    }

    #[test]
    fn cancelled_connection_result_cannot_submit_a_file() {
        let folder = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut io = InMemoryBroker::new([pipe(true, Some(31), |_, _| {
            panic!("等待连接时已停止，不得提交")
        })]);
        io.cancel_on_connect = Some(Arc::clone(&cancel));
        let error = request_on(
            io,
            folder.path(),
            &json!({"id":"stopped","command":"extract"}),
            Duration::from_secs(5),
            &cancel,
            "outer-stopped",
        )
        .unwrap_err();
        assert_eq!(error, "请求已取消");
    }

    #[test]
    fn cancellation_during_connection_polling_does_not_open_a_restored_pipe() {
        let now = Instant::now();
        let opens = Cell::new(0);
        let cancel = AtomicBool::new(false);
        let (result, attempts, _) = connect_pipe_with(
            "offline-pipe",
            true,
            now + Duration::from_secs(1),
            || {
                opens.set(opens.get() + 1);
                if opens.get() <= 2 {
                    Err(std::io::Error::from_raw_os_error(231))
                } else {
                    Ok("restored connection")
                }
            },
            |_| panic!("停止之后不能使用恢复的连接"),
            || Ok(()),
            || {
                check_cancel(&cancel)?;
                Ok(now)
            },
            |_| cancel.store(true, Ordering::Release),
        );
        assert_eq!(result.unwrap_err(), "请求已取消");
        assert_eq!(attempts, 2);
    }

    #[test]
    fn broken_original_connection_without_ack_cannot_confirm_conversion_stopped() {
        let folder = tempfile::tempdir().unwrap();
        let io = InMemoryBroker::new([pipe(true, Some(31), |_, _| {
            Err("connection closed after frame write".into())
        })]);
        let response = request_on(
            io,
            folder.path(),
            &json!({"id":"original","command":"transcribe"}),
            Duration::from_secs(5),
            &AtomicBool::new(false),
            "outer-transcribe",
        )
        .unwrap();
        assert_eq!(response["id"], "original");
        assert_eq!(response["error_kind"], "terminal_unknown");
        assert_ne!(response["ok"], true);
    }

    #[test]
    fn connected_client_submits_keepalive_without_inference_registration() {
        let folder = tempfile::tempdir().unwrap();
        let expected_root = std::fs::canonicalize(folder.path()).unwrap();
        let io = InMemoryBroker::new([pipe(true, Some(31), move |envelope, submitted| {
            assert!(submitted.is_none());
            assert_ne!(envelope["acknowledge_submission"], true);
            assert_eq!(envelope["runtime_dir"], json!(expected_root));
            assert_eq!(
                envelope["diagnostic"]["parent_operation_id"],
                "outer-keepalive"
            );
            assert_eq!(envelope["request"]["command"], "keepalive");
            let answer = broker_frame(&envelope["request"], json!({"ok":true,"keepalive":true}));
            read_broker_terminal(
                &mut answer.as_slice(),
                &envelope["request"]["id"],
                submitted,
                None,
            )
        })]);
        let response = request_with(
            folder.path(),
            &json!({"id":"heartbeat","command":"keepalive"}),
            Duration::from_secs(5),
            &AtomicBool::new(false),
            "outer-keepalive",
            |root, value, timeout, cancel, operation| {
                request_on(io, root, value, timeout, cancel, operation)
            },
        )
        .unwrap();
        assert_eq!(response["keepalive"], true);
    }

    #[test]
    fn screenshot_disconnect_never_queries_replacement_broker_and_waits_for_original_terminal() {
        let folder = tempfile::tempdir().unwrap();
        let io = InMemoryBroker::new([
            pipe(true, Some(31), |envelope, submitted| {
                assert_eq!(envelope["acknowledge_submission"], true);
                assert_eq!(envelope["request"]["image_base64"], "YWJj");
                assert!(envelope.get("cancel_on_disconnect").is_none());
                let id = &envelope["request"]["id"];
                let ack = submission_acknowledgement(&envelope["request"], 41);
                let bytes = broker_frame(&envelope["request"], ack);
                read_broker_terminal(&mut bytes.as_slice(), id, submitted, None)
            }),
            pipe(false, Some(32), |_, _| {
                panic!("不能用换了进程的代理确认原截图终态")
            }),
            pipe(false, Some(31), |envelope, _| {
                assert_eq!(envelope["request"]["command"], "broker-state");
                assert_eq!(envelope["request"]["target_id"], "shot-9");
                Ok(json!({"ok":true,"original_pending":true}))
            }),
            pipe(false, Some(31), |envelope, _| {
                assert_eq!(envelope["request"]["target_id"], "shot-9");
                Ok(json!({"ok":true,"original_pending":false}))
            }),
        ]);
        let error = request_on(
            io.clone(),
            folder.path(),
            &json!({"id":"shot-9","command":"ocr_snapshot","image_base64":"YWJj"}),
            Duration::from_secs(5),
            &AtomicBool::new(false),
            "outer-shot",
        )
        .unwrap_err();
        assert!(error.contains("中断或缺少换行"));
        assert!(
            io.pipes.lock().unwrap().is_empty(),
            "必须等待原任务不再登记"
        );
    }

    #[test]
    fn pre_submission_expiry_and_unobservable_peer_block_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        for (pid, observe, expire, error_fragment) in [
            (None, true, false, "无法确认截图原代理进程"),
            (Some(31), false, false, "无法观察截图原代理退出"),
            (Some(31), true, true, "期限已到，未提交推理"),
        ] {
            let mut io = InMemoryBroker::new([pipe(true, pid, |_, _| {
                panic!("不能满足安全约束时不能提交截图")
            })]);
            io.expire_on_connect = expire;
            io.observe = observe;
            let error = request_on(
                io,
                directory.path(),
                &json!({"id":"shot","command":"ocr_snapshot"}),
                Duration::from_secs(5),
                &AtomicBool::new(false),
                "outer-shot",
            )
            .unwrap_err();
            assert!(error.contains(error_fragment), "{error}");
        }
    }

    #[test]
    fn running_client_cancels_only_the_acknowledged_request_on_an_independent_connection() {
        struct DeferredReply {
            cancel: Arc<AtomicBool>,
            cancellation: Option<mpsc::Receiver<()>>,
            terminal: Cursor<Vec<u8>>,
        }

        impl Read for DeferredReply {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                if let Some(cancellation) = self.cancellation.take() {
                    // 第一帧登记回执已处理；现在取消运行中的请求，而不是阻止提交。
                    self.cancel.store(true, Ordering::Release);
                    cancellation
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|error| std::io::Error::other(format!("未收到取消：{error}")))?;
                }
                self.terminal.read(bytes)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let running_cancel = Arc::clone(&cancel);
        let (cancel_delivered, await_cancel) = mpsc::channel();
        let io = InMemoryBroker::new([
            pipe(true, Some(31), move |envelope, submitted| {
                assert_eq!(envelope["acknowledge_submission"], true);
                let request = &envelope["request"];
                let ack = broker_frame(request, submission_acknowledgement(request, 41));
                let terminal = broker_frame(
                    request,
                    json!({
                        "ok": false, "error_kind": "cancelled", "error": "document cancelled"
                    }),
                );
                let input = Cursor::new(ack).chain(DeferredReply {
                    cancel: running_cancel,
                    cancellation: Some(await_cancel),
                    terminal: Cursor::new(terminal),
                });
                read_broker_terminal(&mut BufReader::new(input), &request["id"], submitted, None)
            }),
            pipe(false, Some(31), move |envelope, submitted| {
                assert!(submitted.is_none());
                assert_eq!(envelope["request"]["id"], "cancel-job-9");
                assert_eq!(envelope["request"]["target_id"], "job-9");
                assert_eq!(envelope["request"]["command"], "cancel");
                cancel_delivered.send(()).unwrap();
                Ok(json!({"ok":true,"accepted":true}))
            }),
        ]);
        let outcome = request_on(
            io,
            root.path(),
            &json!({"id":"job-9","command":"extract"}),
            Duration::from_secs(5),
            &cancel,
            "outer-job",
        )
        .unwrap();
        assert_eq!(outcome["id"], "job-9");
        assert_eq!(outcome["error_kind"], "cancelled");
        assert_eq!(outcome["error"], "document cancelled");
    }

    #[test]
    fn real_cancel_exchange_obeys_its_own_deadline_and_preserves_rejection() {
        let root = Path::new("offline-runtime");
        for response in [
            Ok(json!({"ok":true,"accepted":true})),
            Ok(json!({"ok":false,"error":"unknown request"})),
            Err("cancellation pipe disconnected".to_owned()),
        ] {
            let remote = response.clone();
            let io = InMemoryBroker::new([pipe(false, Some(31), move |envelope, submitted| {
                assert!(submitted.is_none());
                assert_eq!(
                    envelope["request"],
                    json!({
                        "id":"cancel-job","command":"cancel","target_id":"job"
                    })
                );
                assert_eq!(envelope["diagnostic"]["parent_operation_id"], "job");
                remote
            })]);
            let (_, reply) =
                spawn_cancellation(io, root, &json!({"id":"job"}), "job", "cancel-job").unwrap();
            let result = reply.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(result, response.and_then(super::super::checked).map(|_| ()));
        }
        let mut io = InMemoryBroker::new([pipe(false, Some(31), |_, _| {
            panic!("连接用尽取消期限后不得发送取消")
        })]);
        io.expire_on_connect = true;
        let (_, reply) =
            spawn_cancellation(io, root, &json!({"id":"job"}), "job", "cancel-job").unwrap();
        assert_eq!(
            reply
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err(),
            "取消接口期限已到"
        );
    }

    #[test]
    fn cancellation_response_reports_acceptance_without_exposing_remote_reason() {
        use super::super::super::test_diagnostics::capture;

        let envelope = json!({
            "request":{"id":"cancel-job","command":"cancel","target_id":"job"}
        });
        for (body, failure, accepted) in [
            (json!({"ok":true,"accepted":false}), false, Some("false")),
            (json!({"ok":true,"accepted":true}), false, Some("true")),
            (
                json!({"ok":false,"error":"private-provider-reason"}),
                true,
                None,
            ),
        ] {
            let io = InMemoryBroker::new([pipe(false, Some(31), move |request, submitted| {
                let bytes = broker_frame(&request["request"], body);
                read_broker_terminal(
                    &mut bytes.as_slice(),
                    &request["request"]["id"],
                    submitted,
                    None,
                )
            })]);
            let (result, events) =
                capture(|| send_cancellation(&io, &envelope, io.now() + Duration::from_secs(1)));
            assert_eq!(result.is_err(), failure);
            let emitted_acceptance = events
                .iter()
                .find(|entry| {
                    entry
                        .get("event")
                        .is_some_and(|name| name == "xberg_cancel_completed")
                })
                .and_then(|entry| entry.get("accepted"))
                .map(String::as_str);
            assert_eq!(
                emitted_acceptance, accepted,
                "回复成功不一定接受了请求级取消"
            );
            assert_eq!(
                events.iter().any(|entry| {
                    entry
                        .get("event")
                        .is_some_and(|name| name == "xberg_cancel_failed")
                        && entry["stage"] == "cancel_exchange"
                }),
                failure
            );
            assert!(events
                .iter()
                .flat_map(|entry| entry.values())
                .all(|field| !field.contains("private-provider-reason")));
        }
    }

    #[test]
    fn screenshot_response_thread_crash_recovers_registration_only_if_acknowledged() {
        struct Crash;
        impl Read for Crash {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("模拟响应线程不可继续");
            }
        }

        let root = tempfile::tempdir().unwrap();
        for acknowledged in [false, true] {
            let mut pipes = vec![pipe(true, Some(31), move |envelope, submitted| {
                let request = &envelope["request"];
                let ack = if acknowledged {
                    broker_frame(request, submission_acknowledgement(request, 41))
                } else {
                    Vec::new()
                };
                let input = Cursor::new(ack).chain(Crash);
                read_broker_terminal(&mut BufReader::new(input), &request["id"], submitted, None)
            })];
            if acknowledged {
                pipes.push(pipe(false, Some(31), |envelope, _| {
                    assert_eq!(envelope["request"]["command"], "broker-state");
                    assert_eq!(envelope["request"]["target_id"], "snapshot");
                    Ok(json!({"ok":true,"original_pending":false}))
                }));
            }
            let io = InMemoryBroker::new(pipes);
            let error = request_on(
                io.clone(),
                root.path(),
                &json!({"id":"snapshot","command":"ocr_snapshot"}),
                Duration::from_secs(5),
                &AtomicBool::new(false),
                "outer-snapshot",
            )
            .unwrap_err();
            assert!(error.contains("响应线程退出"), "{error}");
            assert!(
                io.pipes.lock().unwrap().is_empty(),
                "已登记的原任务必须确认结束"
            );
        }
    }

    #[test]
    fn connection_polling_distinguishes_busy_pipe_from_access_error() {
        use super::super::super::test_diagnostics::capture;

        let start = Instant::now();
        let clock = Cell::new(start);
        let (result, events) = capture(|| {
            connect_with(
                true,
                start + Duration::from_secs(20),
                || Ok("offline-pipe".into()),
                |name, allow_start, deadline| {
                    let mut errors = [5, 231, 5].into_iter();
                    connect_pipe_with(
                        name,
                        allow_start,
                        deadline,
                        || Err::<(), _>(std::io::Error::from_raw_os_error(errors.next().unwrap())),
                        |_| panic!("拒绝连接时不能核验替代进程"),
                        || Ok(()),
                        || Ok(clock.get()),
                        |duration| clock.set(clock.get() + duration.max(Duration::from_secs(5))),
                    )
                },
            )
        });
        assert!(result.unwrap_err().contains("连接超时"));
        assert_eq!(
            clock.get(),
            start + Duration::from_secs(10),
            "等待后台也不能超出启动上限"
        );
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| {
                event
                    .get("event")
                    .is_some_and(|name| name == "xberg_broker_connect_attempt_failed")
            })
            .collect();
        assert_eq!(warnings.len(), 2, "忙管道应继续等待，而不误报拒绝访问");
        assert!(warnings
            .iter()
            .all(|event| event["error_code"].contains('5')));
    }

    #[test]
    fn missing_runtime_reports_preflight_failure_without_attempting_transport() {
        use super::super::super::test_diagnostics::capture;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing-runtime");
        let (result, events) = capture(|| {
            request(
                &root,
                &json!({"id":"missing-root","command":"extract","text":"private-caller-input"}),
                Duration::from_secs(2),
                &AtomicBool::new(false),
                "outer-operation",
            )
        });
        assert!(result.unwrap_err().contains("Xberg 目录不可读"));
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "xberg_client_preflight_failed")
                && event["stage"] == "runtime_directory"
        }));
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "xberg_client_request_failed")
                && event["stage"] == "transport_or_cancel"
        }));
        assert!(!events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "xberg_broker_connect_started")
        }));
        assert!(!events
            .iter()
            .flat_map(|event| event.values())
            .any(|value| value.contains("private-caller-input")));
    }

    #[test]
    fn client_logs_sanitized_remote_failure_and_keepalive_without_response_body() {
        use super::super::super::test_diagnostics::capture;

        let folder = tempfile::tempdir().unwrap();
        let (_, events) = capture(|| {
            for (command, terminal) in [
                (
                    "extract",
                    json!({
                        "ok":false,"error_kind":"private-kind","error":"private-error",
                        "code":5,"document":{"content":"private-document"}
                    }),
                ),
                ("keepalive", json!({"ok":true,"running":true})),
                ("formats", json!({"ok":true,"markdown":"private-markdown"})),
            ] {
                let io = InMemoryBroker::new([pipe(true, Some(31), move |envelope, submitted| {
                    let message = broker_frame(&envelope["request"], terminal);
                    read_broker_terminal(
                        &mut message.as_slice(),
                        &envelope["request"]["id"],
                        submitted,
                        None,
                    )
                })]);
                let _ = request_with(
                    folder.path(),
                    &json!({"id":"cmd-1","command":command,"payload":"private-request"}),
                    Duration::from_secs(5),
                    &AtomicBool::new(false),
                    "diag-check",
                    |root, value, timeout, cancel, operation| {
                        request_on(io, root, value, timeout, cancel, operation)
                    },
                )
                .unwrap();
            }
        });
        let response = events
            .iter()
            .find(|event| {
                event
                    .get("event")
                    .is_some_and(|name| name == "xberg_response_failed")
            })
            .unwrap();
        assert_eq!(response["error_kind"], "remote_error");
        assert_eq!(response["stage"], "remote");
        assert!(response["error_code"].contains('5'));
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "xberg_response_completed")
                && event
                    .get("command")
                    .is_some_and(|command| command == "keepalive")
        }));
        assert!(events
            .iter()
            .flat_map(|event| event.values())
            .all(|field| !field.contains("private-")));
    }

    #[test]
    fn verified_connection_can_only_reuse_an_authenticated_pipe() {
        for (pid, qualified) in [(None, false), (Some(31), false), (Some(31), true)] {
            let outcome = verify_peer_in(
                "connected pipe",
                |_| pid,
                |peer| (peer == 31 && qualified).then_some(()),
            );
            if qualified {
                assert_eq!(outcome.unwrap(), "connected pipe");
            } else {
                assert!(outcome.unwrap_err().contains("不能复用其他安装或会话"));
            }
        }
    }

    #[test]
    fn inference_budget_fails_before_io_when_absolute_deadline_overflows() {
        use super::super::super::test_diagnostics::capture;
        let started = Instant::now() + QUERY_TIMEOUT * 2;
        let timeout = Duration::MAX - QUERY_TIMEOUT;
        let (result, events) = capture(|| preflight_on(Path::new("no-read-needed"), timeout, started));
        assert!(result.unwrap_err().contains("期限过大"));
        assert!(events.iter().any(|event| event["stage"] == "deadline_range"));
    }

    #[test]
    fn cli_connect_retries_busy_but_stops_opening_as_soon_as_it_is_cancelled() {
        for interrupt in [false, true] {
            let opens = Cell::new(0);
            let cancel = AtomicBool::new(false);
            let outcome = connect_cli_with(
                Instant::now() + Duration::from_secs(2),
                &cancel,
                || Ok("local-host".into()),
                |name| {
                    assert_eq!(name, "local-host");
                    let attempt = opens.get();
                    opens.set(attempt + 1);
                    match attempt {
                        0 | 1 => Err(std::io::Error::from_raw_os_error(231)),
                        2 if !interrupt => Ok(String::from("original connection")),
                        _ => panic!("不能在取消后继续打开连接"),
                    }
                },
                |peer| Ok(format!("{peer}: verified")),
                |_| { cancel.store(interrupt, Ordering::Release); },
            );
            if interrupt {
                assert_eq!(outcome.unwrap_err(), "请求已取消");
                assert_eq!(opens.get(), 2);
            } else {
                assert_eq!(outcome.unwrap(), "original connection: verified");
                assert_eq!(opens.get(), 3);
            }
        }
    }

    struct CliFixture<P> {
        opened: std::cell::RefCell<Option<P>>,
        cancel_after_connect: bool,
    }

    impl<P: Read + Write> CliTransport for CliFixture<P> {
        type Pipe = P;

        fn connect(&self, deadline: Instant, cancel: &AtomicBool) -> Result<P, String> {
            check_budget(deadline, cancel)?;
            let pipe = self.opened.borrow_mut().take().expect("只允许一次连接");
            if self.cancel_after_connect {
                cancel.store(true, Ordering::Release);
            }
            Ok(pipe)
        }

        fn interruptible<T>(
            &self,
            deadline: Instant,
            cancel: &AtomicBool,
            run: impl FnOnce() -> Result<T, String>,
        ) -> Result<T, String> {
            check_budget(deadline, cancel)?;
            let result = run();
            check_budget(deadline, cancel)?;
            result
        }
    }

    #[test]
    fn granted_cli_lease_keeps_its_connection_and_revokes_on_cancel_before_handshake() {
        for cancel_after_connect in [false, true] {
            let reads = Cell::new(0);
            let pipe = ScriptedConnection::new(|request: &Value| {
                reads.set(reads.get() + 1);
                vec![json!({"id":request["id"],"ok":true,"jchtools_broker_protocol":BROKER_PROTOCOL})]
            });
            let io = CliFixture { opened: std::cell::RefCell::new(Some(pipe)), cancel_after_connect };
            let cancel = AtomicBool::new(false);
            let outcome = startup_lease_on(&io, Duration::from_secs(2), &cancel);
            if cancel_after_connect {
                assert!(matches!(outcome, Err(error) if error == "请求已取消"));
                assert_eq!(reads.get(), 0);
            } else {
                let held = outcome.ok().expect("须把应答所在的租约连接交还给客户端");
                assert_eq!(held.envelope["request"]["command"], "broker-lease");
                assert_eq!(reads.get(), 1);
            }
        }
        let io = CliFixture::<Cursor<Vec<u8>>> {
            opened: std::cell::RefCell::new(None), cancel_after_connect: false,
        };
        let invalid = startup_lease_on(&io, Duration::MAX, &AtomicBool::new(false));
        assert!(matches!(invalid, Err(error) if error.contains("租约期限无效")));
    }

    #[test]
    fn cli_inference_distinguishes_ack_from_terminal_on_its_original_connection() {
        for lose_terminal in [false, true] {
            let submissions = Cell::new(0);
            let pipe = ScriptedConnection::new(|request: &Value| {
                assert_eq!(request["id"], "ocr");
                submissions.set(submissions.get() + 1);
                let mut replies = vec![submission_acknowledgement(request, 4)];
                if !lose_terminal {
                    replies.push(json!({
                        "id":"ocr","ok":true,"text":"original result",
                        "jchtools_broker_protocol":BROKER_PROTOCOL
                    }));
                }
                replies
            });
            let io = CliFixture { opened: std::cell::RefCell::new(Some(pipe)), cancel_after_connect: false };
            let root = tempfile::tempdir().unwrap();
            let response = request_cli_on(
                &io,
                root.path(),
                &json!({"id":"ocr","command":"ocr_snapshot"}),
                Duration::from_secs(2),
                &AtomicBool::new(false),
                "cli-operation",
            );
            if lose_terminal {
                assert!(response.is_err(), "受理确认绝不是成功的识别结果");
            } else {
                assert_eq!(response.unwrap()["text"], "original result");
            }
            assert_eq!(submissions.get(), 1);
        }
    }

    #[test]
    fn original_broker_observation_rejects_nonpeer_files_and_missing_processes() {
        let observer = WindowsRequestIo;
        let file = tempfile::tempfile().unwrap();
        assert!(observer.server_pid(&file).is_none(), "普通文件不是已验证的原代理");
        let current = observer.observe_exit(std::process::id()).expect("可观察自己的进程");
        assert!(!observer.exited(&current));
        assert!(observer.observe_exit(0).is_none(), "PID 未知时不能建立观察句柄");
    }

    #[test]
    fn lease_requires_explicit_acceptance_on_its_own_connection() {
        for (protocol, accepted) in [(BROKER_PROTOCOL, true), (BROKER_PROTOCOL, false), (3, true)] {
            let mut pipe = ScriptedConnection::new(move |request: &Value| {
                assert_eq!(request["command"], "broker-lease");
                vec![json!({
                    "id": request["id"], "ok": accepted,
                    "error":"共享后台正在收尾，尚未提交识别",
                    "jchtools_broker_protocol":protocol
                })]
            });
            let result = acquire_lease(&mut pipe);
            match (protocol, accepted) {
                (BROKER_PROTOCOL, true) => result.unwrap(),
                (BROKER_PROTOCOL, false) => assert!(result.unwrap_err().contains("尚未提交识别")),
                _ => assert!(result.unwrap_err().contains("协议不兼容")),
            }
        }
    }

    #[test]
    fn cli_connection_never_resends_after_lost_ack_and_cannot_write_after_cancel() {
        let request = json!({"id":"cli","command":"ocr_snapshot","image_base64":"fixture"});
        let mut attempts = 0;
        {
            let mut pipe = ScriptedConnection::new(|request: &Value| {
                attempts += 1;
                assert_eq!(request["id"], "cli");
                Vec::new()
            });
            let root = Path::new("test-assets");
            assert!(exchange_cli(&mut pipe, root, &request, "parent", || Err("请求已取消".into()))
                .unwrap_err().contains("取消"));
            assert!(exchange_cli(&mut pipe, root, &request, "parent", || Ok(())).is_err());
            assert_eq!(pipe.envelope["cancel_on_disconnect"], true);
            assert_eq!(pipe.envelope["acknowledge_submission"], true);
        }
        assert_eq!(attempts, 1);
    }

    struct ScriptedConnection<F> {
        input: Cursor<Vec<u8>>,
        envelope: Value,
        reply: F,
    }

    impl<F> ScriptedConnection<F> {
        fn new(reply: F) -> Self {
            Self { input: Cursor::new(Vec::new()), envelope: Value::Null, reply }
        }
    }

    impl<F> Read for ScriptedConnection<F> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl<F: FnMut(&Value) -> Vec<Value>> Write for ScriptedConnection<F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            assert!(self.envelope.is_null(), "不能重发原请求");
            self.envelope = serde_json::from_slice(bytes)?;
            for reply in (self.reply)(&self.envelope["request"]) {
                serde_json::to_writer(self.input.get_mut(), &reply)?;
                self.input.get_mut().push(b'\n');
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn exchange_without_io_deadline_does_not_write_a_request() {
        struct Unavailable;
        impl Write for Unavailable {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                panic!("看门狗启动失败不得发送请求");
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("看门狗启动失败不得刷新管道");
            }
        }
        impl Read for Unavailable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("看门狗启动失败不得读取响应");
            }
        }
        let error = exchange_stream(
            Unavailable,
            None,
            &json!({"request":{"id":"never-sent","command":"extract"}}),
            Duration::from_secs(1),
            Some(&AtomicBool::new(false)),
            |_| Err("无法设置共享管道通信期限".into()),
            || panic!("未建立阻塞 I/O 看门狗不能开始写请求"),
        )
        .unwrap_err();
        assert!(error.contains("通信期限"));
    }

    #[test]
    fn before_write_cancellation_leaves_the_original_pipe_empty() {
        let mut bytes = Cursor::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let error = exchange_stream(
            &mut bytes,
            Some(31),
            &json!({"request":{"id":"original","command":"extract"}}),
            Duration::from_secs(1),
            Some(&AtomicBool::new(false)),
            |timeout| {
                cancel.store(true, Ordering::Release);
                IoDeadline::start(timeout, || Ok(()), |_| {})
            },
            || check_cancel(&cancel),
        )
        .unwrap_err();
        assert_eq!(error, "请求已取消");
        assert!(bytes.into_inner().is_empty());
    }

    #[test]
    fn exchange_flushes_request_and_preserves_the_validated_terminal() {
        use super::super::super::test_diagnostics::capture;

        struct Exchange<'a> {
            outgoing: &'a mut Vec<u8>,
            incoming: Cursor<Vec<u8>>,
            flushed: bool,
        }
        impl Write for Exchange<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.outgoing.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushed = true;
                Ok(())
            }
        }
        impl Read for Exchange<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                assert!(self.flushed, "必须先交付请求才能读取响应");
                self.incoming.read(bytes)
            }
        }
        let envelope = json!({
            "runtime_dir":"runtime",
            "request":{"id":"query-42","command":"keepalive"}
        });
        for id in ["query-42", "another-query"] {
            let terminal = json!({
                "id":id,"ok":false,"error_kind":"shared_runtime",
                "error":"engine busy","jchtools_broker_protocol":BROKER_PROTOCOL
            });
            let mut sent = Vec::new();
            let mut received = Vec::new();
            write_json(&mut received, &terminal).unwrap();
            let (result, events) = capture(|| {
                exchange_stream(
                    Exchange {
                        outgoing: &mut sent,
                        incoming: Cursor::new(received),
                        flushed: false,
                    },
                    None,
                    &envelope,
                    Duration::from_secs(5),
                    None,
                    |timeout| IoDeadline::start(timeout, || Ok(()), |_| {}),
                    || Ok(()),
                )
            });
            assert_eq!(read_json(&mut sent.as_slice()).unwrap(), envelope);
            if id == "query-42" {
                assert_eq!(result.unwrap(), terminal);
                assert!(events.iter().any(|fields| {
                    fields
                        .get("event")
                        .is_some_and(|name| name == "xberg_response_received")
                        && fields["request_id"] == "query-42"
                }));
            } else {
                assert!(result.unwrap_err().contains("响应 ID 不匹配"));
                assert!(events.iter().any(|fields| {
                    fields
                        .get("event")
                        .is_some_and(|name| name == "xberg_exchange_failed")
                        && fields["stage"] == "read_and_protocol"
                }));
                assert!(!events.iter().any(|fields| {
                    fields
                        .get("event")
                        .is_some_and(|name| name == "xberg_response_received")
                }));
            }
        }
    }

    #[test]
    fn cancellation_waits_for_registration_then_for_original_terminal() {
        let start = Instant::now();
        for command in ["extract", "ocr_snapshot"] {
            let value = json!({"id":"job-42","command":command});
            let user_cancel = AtomicBool::new(false);
            let submitted = AtomicBool::new(false);
            let stage = Cell::new(0);
            let result = RequestWait {
                value: &value,
                cancel: &user_cancel,
                submitted: &submitted,
                deadline: start,
            }
            .terminal(
                || {
                    let turn = stage.get();
                    stage.set(turn + 1);
                    match turn {
                        0 => Err(mpsc::RecvTimeoutError::Timeout),
                        1 => {
                            submitted.store(true, Ordering::Release);
                            Err(mpsc::RecvTimeoutError::Timeout)
                        }
                        2 => Err(mpsc::RecvTimeoutError::Timeout),
                        3 => Ok(Ok(json!({"ok":false,"error_kind":"cancelled"}))),
                        _ => panic!("终态必须结束等待"),
                    }
                },
                || start,
                |target, cancel_id| {
                    assert_eq!(stage.get(), 2, "超时也不能越过登记确认");
                    assert_eq!(target, "job-42");
                    assert_eq!(cancel_id, "cancel-job-42");
                    let (send, receive) = mpsc::channel();
                    send.send(Ok(())).unwrap();
                    Ok((start + Duration::from_secs(1), receive))
                },
                || panic!("原连接仍可交付"),
            )
            .unwrap();
            assert_eq!(stage.get(), 4, "取消确认不能代替原请求终态");
            assert_eq!(result["error_kind"], "timeout");
        }
    }

    #[test]
    fn expired_cancel_does_not_release_document_or_snapshot_before_original_terminal() {
        let expired = Instant::now();
        for command in ["extract", "ocr_snapshot"] {
            let value = json!({"id":"job","command":command});
            let stage = Cell::new(0);
            let result = RequestWait {
                value: &value,
                cancel: &AtomicBool::new(true),
                submitted: &AtomicBool::new(true),
                deadline: expired + Duration::from_secs(2),
            }
            .terminal(
                || {
                    let turn = stage.get();
                    stage.set(turn + 1);
                    match turn {
                        0 | 1 => Err(mpsc::RecvTimeoutError::Timeout),
                        2 => Ok(Ok(json!({"ok":false,"error_kind":"cancelled"}))),
                        _ => panic!("必须在原请求终态停止等候"),
                    }
                },
                || expired,
                |_, _| {
                    let (send, receive) = mpsc::channel();
                    send.send(Err("cancel pipe refused".into())).unwrap();
                    Ok((expired, receive))
                },
                || panic!("原连接仍可交付"),
            );
            assert_eq!(result.unwrap()["error_kind"], "cancelled", "{command}");
            assert_eq!(stage.get(), 3, "{command} 必须等待原请求终态");
        }
    }

    #[test]
    fn failed_cancel_and_failed_terminal_report_the_right_recovery_state() {
        let start = Instant::now();
        for (command, expected) in [
            ("extract", "原请求已结束或原代理已退出"),
            ("ocr_snapshot", "原请求已结束或原代理已退出"),
        ] {
            let value = json!({"id":"job","command":command});
            let stage = Cell::new(0);
            let result = RequestWait {
                value: &value,
                cancel: &AtomicBool::new(true),
                submitted: &AtomicBool::new(true),
                deadline: start + Duration::from_secs(2),
            }
            .terminal(
                || {
                    let turn = stage.get();
                    stage.set(turn + 1);
                    if turn == 0 {
                        Err(mpsc::RecvTimeoutError::Timeout)
                    } else {
                        Ok(Err("terminal disconnected".into()))
                    }
                },
                || start,
                |_, _| {
                    let (send, receive) = mpsc::channel();
                    send.send(Err("cancel rejected".into())).unwrap();
                    Ok((start + Duration::from_secs(1), receive))
                },
                || panic!("读取端已收割原代理状态"),
            );
            let error = result.unwrap_err();
            assert!(error.contains("terminal disconnected") && error.contains("cancel rejected"));
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn disconnected_response_waits_only_for_a_registered_request() {
        for (command, submitted, expected_wait) in [
            ("ocr_snapshot", false, false),
            ("ocr_snapshot", true, true),
            ("extract", true, true),
        ] {
            let start = Instant::now();
            let value = json!({"id":"snapshot","command":command});
            let waited = Cell::new(false);
            let error = RequestWait {
                value: &value,
                cancel: &AtomicBool::new(false),
                submitted: &AtomicBool::new(submitted),
                deadline: start,
            }
            .terminal(
                || Err(mpsc::RecvTimeoutError::Disconnected),
                || start,
                |_, _| panic!("断开后不能越过登记状态取消"),
                || waited.set(true),
            )
            .unwrap_err();
            assert!(error.contains("响应线程退出"));
            assert_eq!(waited.get(), expected_wait);
        }
    }

    #[test]
    fn lost_snapshot_connection_requires_explicit_terminal_or_original_broker_exit() {
        let turn = Cell::new(0);
        wait_for_disconnected_request(
            || false,
            || match turn.get() {
                0 => Err("disconnected".into()),
                1 => Ok(json!({"ok":true,"running":false})),
                2 => Ok(json!({"ok":true,"original_pending":true,"accepted":true})),
                3 => Ok(json!({"ok":false,"original_pending":false})),
                4 => Ok(json!({"ok":true,"original_pending":false})),
                _ => panic!("终态必须结束等待"),
            },
            || turn.set(turn.get() + 1),
        );
        assert_eq!(turn.get(), 4);

        let turn = Cell::new(0);
        wait_for_disconnected_request(
            || turn.get() != 0,
            || {
                assert_eq!(turn.get(), 0);
                Err("original broker lost".into())
            },
            || turn.set(turn.get() + 1),
        );
        assert_eq!(turn.get(), 1);
    }
}
