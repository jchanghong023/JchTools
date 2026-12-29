//! 当前用户会话专属命名管道：小型状态/控制消息，不传递截图或文字。

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::Command;

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_NO_DATA,
        ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{FlushFileBuffers, PIPE_ACCESS_DUPLEX},
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        Threading::{
            CreateMutexW, GetCurrentThreadId, OpenProcess, OpenThread, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION, THREAD_TERMINATE,
        },
        IO::{CancelSynchronousIo, OVERLAPPED},
    },
};

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn pipe_name() -> Result<String, String> {
    jchtools_assets::snap_ocr_assets::pipe_name()
}

pub(crate) struct InstanceGuard {
    _handle: OwnedNativeHandle,
}

struct OwnedNativeHandle {
    raw: HANDLE,
    close: unsafe extern "system" fn(HANDLE) -> i32,
}

impl Drop for OwnedNativeHandle {
    fn drop(&mut self) {
        // SAFETY: raw 是 Win32 返回并由本守卫独占持有的对象句柄；关闭不终止线程。
        unsafe {
            (self.close)(self.raw);
        }
    }
}

struct ThreadHandle(OwnedNativeHandle);

impl ThreadHandle {
    fn start_deadline(&self, timeout: Duration) -> Result<RequestDeadline, String> {
        let handle = self.0.raw as usize;
        RequestDeadline::start(timeout, move || {
            // SAFETY: 由 OpenThread(THREAD_TERMINATE) 返回，监听线程在 watchdog 结束前保持持有。
            unsafe {
                CancelSynchronousIo(handle as HANDLE);
            }
        })
    }
}

/// 单个客户端不能无限占用唯一管道实例；超时后取消本线程正在等待的同步 I/O。
struct RequestDeadline {
    done: Sender<()>,
    watchdog: Option<std::thread::JoinHandle<()>>,
}
impl RequestDeadline {
    fn start(timeout: Duration, cancel_io: impl FnMut() + Send + 'static) -> Result<Self, String> {
        let (done, receiver) = mpsc::channel();
        let span = tracing::Span::current();
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        let watchdog = std::thread::Builder::new()
            .name("snap-ocr-pipe-deadline".into())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatcher, || {
                    let _entered = span.enter();
                    watch_request(timeout, |wait| receiver.recv_timeout(wait), cancel_io);
                });
            })
            .map_err(|error| format!("截图控制管道计时器启动失败：{error}"))?;
        Ok(Self {
            done,
            watchdog: Some(watchdog),
        })
    }
}
fn watch_request(
    timeout: Duration,
    mut wait_for_done: impl FnMut(Duration) -> Result<(), mpsc::RecvTimeoutError>,
    mut cancel_io: impl FnMut(),
) {
    if wait_for_done(timeout).is_ok() {
        return;
    }
    tracing::warn!(
        event = "ocr_control_deadline_expired",
        stage = "synchronous_io",
        error_type = "timeout",
        "截图控制管道请求期限耗尽"
    );
    // 期限可能落在两次 I/O 之间；持续取消直到服务线程结束该连接。
    loop {
        cancel_io();
        match wait_for_done(Duration::from_millis(10)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl Drop for RequestDeadline {
    fn drop(&mut self) {
        let _ = self.done.send(());
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

/// 单实例锁是 Local（登录会话隔离），相同用户的不同远程登录会话不互相阻塞。
pub(crate) fn claim_instance() -> Result<Option<InstanceGuard>, String> {
    claim_instance_for(pipe_name(), &WINDOWS_INSTANCE)
}

struct InstanceCalls {
    create: unsafe extern "system" fn(*const SECURITY_ATTRIBUTES, i32, *const u16) -> HANDLE,
    close: unsafe extern "system" fn(HANDLE) -> i32,
    last_error: unsafe extern "system" fn() -> u32,
}

const WINDOWS_INSTANCE: InstanceCalls = InstanceCalls {
    create: CreateMutexW,
    close: CloseHandle,
    last_error: GetLastError,
};

fn claim_instance_for(
    pipe: Result<String, String>,
    calls: &InstanceCalls,
) -> Result<Option<InstanceGuard>, String> {
    let pipe = pipe?;
    let identity = pipe.rsplit_once('-').ok_or("后台实例身份无效")?.1;
    let name = wide(&format!("Local\\JchToolsSnapOcr-{identity}"));
    // SAFETY: name 是 NUL 结尾宽字符串；默认权限，不继承，不取得初始所有权。
    let handle = unsafe { (calls.create)(std::ptr::null(), 0, name.as_ptr()) };
    // SAFETY: 成功时也需读取 ERROR_ALREADY_EXISTS；中间未调用其他 Win32 API。
    let status = unsafe { (calls.last_error)() };
    if handle.is_null() {
        tracing::error!(
            event = "ocr_instance_claim_failed",
            stage = "create_mutex",
            error_code = status,
            "截图服务单实例锁创建失败"
        );
        return Err("截图服务单实例锁创建失败".into());
    }
    // 即便已有实例，创建成功返回的句柄也必须关闭。
    let guard = InstanceGuard {
        _handle: OwnedNativeHandle {
            raw: handle,
            close: calls.close,
        },
    };
    Ok((status != ERROR_ALREADY_EXISTS).then_some(guard))
}

/// 单请求一连接；同一个管道实例在请求间 Disconnect/Connect，不留无监听者的空窗。
/// SDDL 仅允许对象所有者（当前登录用户）及 SYSTEM；拒绝远程管道客户端。
pub(crate) fn serve(commands: &Sender<Command>, ready: &mpsc::SyncSender<Result<(), String>>) {
    let Some(((mut pipe, control), server_thread)) = initialize_listener(
        pipe_name(),
        ready,
        || open_server_thread(&WINDOWS_THREAD),
        |name, startup| {
            bind_pipe(name, startup, &WINDOWS_PIPE, |raw| {
                // SAFETY: bind_pipe 验证新建成功，独占句柄在此交给 File。
                unsafe { std::fs::File::from_raw_handle(raw) }
            })
        },
    ) else {
        return;
    };
    serve_clients(
        &mut pipe,
        &control,
        std::iter::repeat(()),
        |timeout| server_thread.start_deadline(timeout),
        is_current_install_gui,
        |command| commands.send(command).is_ok(),
    );
}

fn serve_clients<D>(
    pipe: &mut (impl Read + Write),
    control: &PipeEndpoint,
    connections: impl Iterator<Item = ()>,
    start_deadline: impl Fn(Duration) -> Result<D, String>,
    is_gui: impl Fn(u32) -> bool,
    enqueue: impl Fn(Command) -> bool,
) {
    for () in connections {
        match control.connect() {
            // Win32 返回 ERROR_PIPE_CONNECTED 表示客户端先于监听调用连接。
            Ok(()) | Err(ERROR_PIPE_CONNECTED) => {
                serve_connection(
                    pipe,
                    control,
                    Duration::from_secs(15),
                    &start_deadline,
                    &is_gui,
                    |value, span| dispatch_to_service(value, span, &enqueue),
                );
            }
            Err(error_code) => {
                tracing::warn!(
                    event = "ocr_control_connection_failed",
                    stage = "connect",
                    error_code,
                    "截图控制管道连接失败"
                );
                if error_code == ERROR_NO_DATA {
                    // 客户端已关闭而管道仍处于连接状态，必须先断开才能再次监听。
                    control.disconnect();
                }
            }
        }
    }
}

struct ThreadCalls {
    current: unsafe extern "system" fn() -> u32,
    open: unsafe extern "system" fn(u32, i32, u32) -> HANDLE,
    close: unsafe extern "system" fn(HANDLE) -> i32,
    last_error: unsafe extern "system" fn() -> u32,
}

const WINDOWS_THREAD: ThreadCalls = ThreadCalls {
    current: GetCurrentThreadId,
    open: OpenThread,
    close: CloseHandle,
    last_error: GetLastError,
};

fn open_server_thread(calls: &ThreadCalls) -> Result<ThreadHandle, u32> {
    // SAFETY: GetCurrentThreadId 无参数且无副作用，仅返回当前线程 ID。
    let thread_id = unsafe { (calls.current)() };
    // SAFETY: 句柄不继承，仅请求 CancelSynchronousIo 所需权限；非空句柄由守卫唯一释放。
    let server_thread = unsafe { (calls.open)(THREAD_TERMINATE, 0, thread_id) };
    if server_thread.is_null() {
        // SAFETY: 紧接失败的 OpenThread，读取本线程 Win32 错误码。
        Err(unsafe { (calls.last_error)() })
    } else {
        Ok(ThreadHandle(OwnedNativeHandle {
            raw: server_thread,
            close: calls.close,
        }))
    }
}

fn initialize_listener<P, T>(
    name: Result<String, String>,
    ready: &mpsc::SyncSender<Result<(), String>>,
    open_thread: impl FnOnce() -> Result<T, u32>,
    create_pipe: impl FnOnce(&[u16], Instant) -> Result<P, String>,
) -> Option<(P, T)> {
    let name = match name {
        Ok(name) => name,
        Err(reason) => {
            // 身份失败时禁止回退到其他用户或匿名端点。
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    let startup = Instant::now();
    tracing::info!(
        event = "ocr_control_listener_started",
        "开始监听截图控制管道"
    );
    let name = wide(&name);
    let server_thread = match open_thread() {
        Ok(thread) => thread,
        Err(error_code) => {
            tracing::error!(
                event = "ocr_control_listener_failed",
                stage = "open_thread",
                error_type = "win32",
                error_code,
                elapsed_ms = crate::logging::elapsed_ms(startup),
                "截图控制管道请求期限初始化失败"
            );
            let _ = ready.send(Err("截图控制管道无法设置请求期限".into()));
            return None;
        }
    };
    let pipe = match create_pipe(&name, startup) {
        Ok(pipe) => pipe,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    if ready.send(Ok(())).is_err() {
        tracing::warn!(
            event = "ocr_control_listener_aborted",
            stage = "ready_ack",
            error_type = "disconnected",
            elapsed_ms = crate::logging::elapsed_ms(startup),
            "截图后台已放弃启动，释放管道及监听线程句柄"
        );
        return None;
    }
    tracing::info!(
        event = "ocr_control_listener_ready",
        elapsed_ms = crate::logging::elapsed_ms(startup),
        "截图控制管道已监听"
    );
    Some((pipe, server_thread))
}

/// 创建命名管道并移交独占句柄；安全描述符只在创建期间存活。
fn bind_pipe<P>(
    name: &[u16],
    startup: Instant,
    calls: &'static PipeCalls,
    adopt: impl FnOnce(HANDLE) -> P,
) -> Result<(P, PipeEndpoint), String> {
    let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;OW)");
    let descriptor = match PipeSecurity::convert(&sddl, calls) {
        Ok(descriptor) => descriptor,
        Err(convert_error) => {
            tracing::error!(
                event = "ocr_control_listener_failed",
                stage = "security_descriptor",
                error_code = convert_error,
                elapsed_ms = crate::logging::elapsed_ms(startup),
                "截图控制管道权限初始化失败"
            );
            return Err(format!("截图控制管道权限初始化失败：{convert_error}"));
        }
    };
    let Ok(length) = u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()) else {
        tracing::error!(
            event = "ocr_control_listener_failed",
            stage = "security_size",
            error_type = "size_overflow",
            elapsed_ms = crate::logging::elapsed_ms(startup),
            "截图控制管道权限结构尺寸无效"
        );
        return Err("截图控制管道权限结构尺寸无效".into());
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: length,
        lpSecurityDescriptor: descriptor.descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: 名称为 NUL 结尾，权限结构及其中的安全描述符在调用期间均存活。
    let raw = unsafe {
        (calls.create)(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &raw const attributes,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        // 释放安全描述符前取创建错误码，LocalFree 可能覆盖该错误码。
        // SAFETY: 本次 CreateNamedPipeW 已返回失败，中间未调用其他 Win32 API。
        let create_error = unsafe { (calls.last_error)() };
        drop(descriptor);
        tracing::error!(
            event = "ocr_control_listener_failed",
            stage = "create_pipe",
            error_code = create_error,
            elapsed_ms = crate::logging::elapsed_ms(startup),
            "截图控制管道创建失败"
        );
        return Err(format!("截图控制管道创建失败：{create_error}"));
    }
    let pipe = adopt(raw);
    drop(descriptor);
    Ok((pipe, PipeEndpoint { raw, calls }))
}

struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    calls: &'static PipeCalls,
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: 只释放转换成功后的本地分配，描述符由本守卫独占。
        unsafe {
            (self.calls.free_security)(self.descriptor);
        }
    }
}

impl PipeSecurity {
    fn convert(sddl: &[u16], calls: &'static PipeCalls) -> Result<Self, u32> {
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: sddl 以 NUL 结尾，descriptor 是可写的指针出参。
        let converted = unsafe {
            (calls.convert_security)(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 {
            // SAFETY: 立即读取本次权限转换失败的错误码。
            Err(unsafe { (calls.last_error)() })
        } else {
            Ok(Self { descriptor, calls })
        }
    }
}

/// 客户端诊断 ID 仅允许短 ASCII 字母数字与 `-_.`，拒绝路径与正文混入日志关联。
fn valid_diagnostic_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

struct RequestRead {
    bytes: Vec<u8>,
    terminated: bool,
}

/// 按行读取一条控制请求（单行上限 4096 字节）：读到换行即终止；
/// 读取失败或超限时 terminated 为 false，由调用方按框架错误处理，
/// 读取耗时超过期限时由调用方走超时路径。
fn read_request_line<R: Read>(
    reader: &mut R,
    started: Instant,
    timed_out: impl Fn() -> bool,
    peer_pid: Option<u32>,
) -> RequestRead {
    let mut request = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    let mut terminated = false;
    while request.len() < 4096 && !timed_out() {
        if let Err(error) = reader.read_exact(&mut byte) {
            tracing::warn!(
                event = "ocr_control_read_failed",
                stage = "read",
                error_type = "io",
                error_code = error.raw_os_error(),
                peer_pid,
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图控制消息读取失败"
            );
            break;
        }
        if byte[0] == b'\n' {
            terminated = true;
            break;
        }
        request.push(byte[0]);
    }
    RequestRead {
        bytes: request,
        terminated,
    }
}

/// 处理单个已连接客户端：读取一条控制请求、分派到服务、写回响应并记录
/// 结果日志，最后断开本连接；请求期限由 request_timeout 与挂靠 server_thread
/// 的同步 I/O 取消共同保障。
fn serve_connection<D>(
    pipe: &mut (impl Read + Write),
    control: &impl PipeControl,
    request_timeout: Duration,
    start_deadline: impl FnOnce(Duration) -> Result<D, String>,
    is_gui: impl FnOnce(u32) -> bool,
    dispatch: impl FnOnce(Value, tracing::Span) -> Result<Value, DispatchFailure>,
) {
    let connection_span = crate::logging::operation_span("snap_ocr_control", "connection");
    let _connection_entered = connection_span.enter();
    let connection_started = Instant::now();
    let peer_pid = control.peer_pid();
    tracing::debug!(
        event = "ocr_control_connection_started",
        peer_pid,
        "收到截图控制管道连接"
    );
    with_request_deadline(
        connection_started,
        peer_pid,
        || start_deadline(request_timeout),
        || {
            let started = Instant::now();
            handle_request(
                pipe,
                peer_pid,
                started,
                || started.elapsed() >= request_timeout,
                is_gui,
                dispatch,
                || control.flush_response(),
            );
        },
        || control.disconnect(),
    );
}

trait PipeControl {
    fn peer_pid(&self) -> Option<u32>;
    fn flush_response(&self) -> Result<(), u32>;
    fn disconnect(&self);
}

/// 函数表仅替换系统调用；生产和离线测试共享权限装配、状态解码和资源释放。
struct PipeCalls {
    convert_security:
        unsafe extern "system" fn(*const u16, u32, *mut PSECURITY_DESCRIPTOR, *mut u32) -> i32,
    free_security: unsafe extern "system" fn(HLOCAL) -> HLOCAL,
    create: unsafe extern "system" fn(
        *const u16,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        *const SECURITY_ATTRIBUTES,
    ) -> HANDLE,
    connect: unsafe extern "system" fn(HANDLE, *mut OVERLAPPED) -> i32,
    client_pid: unsafe extern "system" fn(HANDLE, *mut u32) -> i32,
    flush: unsafe extern "system" fn(HANDLE) -> i32,
    disconnect: unsafe extern "system" fn(HANDLE) -> i32,
    last_error: unsafe extern "system" fn() -> u32,
}

const WINDOWS_PIPE: PipeCalls = PipeCalls {
    convert_security: ConvertStringSecurityDescriptorToSecurityDescriptorW,
    free_security: LocalFree,
    create: CreateNamedPipeW,
    connect: ConnectNamedPipe,
    client_pid: GetNamedPipeClientProcessId,
    flush: FlushFileBuffers,
    disconnect: DisconnectNamedPipe,
    last_error: GetLastError,
};

// 不拥有句柄；监听器创建的 File 在每次连接存续期间保持句柄有效。
struct PipeEndpoint {
    raw: HANDLE,
    calls: &'static PipeCalls,
}

impl PipeEndpoint {
    fn connect(&self) -> Result<(), u32> {
        // SAFETY: raw 是服务持有的同步管道句柄；同步模式不使用 OVERLAPPED。
        let connected = unsafe { (self.calls.connect)(self.raw, std::ptr::null_mut()) };
        self.status(connected)
    }

    fn status(&self, returned: i32) -> Result<(), u32> {
        if returned == 0 {
            // SAFETY: 在失败系统调用后立即读取本线程的错误码。
            Err(unsafe { (self.calls.last_error)() })
        } else {
            Ok(())
        }
    }
}

impl PipeControl for PipeEndpoint {
    fn peer_pid(&self) -> Option<u32> {
        let mut pid = 0;
        // SAFETY: raw 是已连接的有效管道句柄，pid 是可写的 DWORD 出参。
        let queried = unsafe { (self.calls.client_pid)(self.raw, &raw mut pid) };
        (queried != 0).then_some(pid)
    }

    fn flush_response(&self) -> Result<(), u32> {
        // SAFETY: raw 是写入响应的 File 所持有的原始句柄。
        let flushed = unsafe { (self.calls.flush)(self.raw) };
        self.status(flushed)
    }

    fn disconnect(&self) {
        // SAFETY: 断开只释放客户端连接，不关闭仍由 File 持有的有效句柄。
        unsafe {
            (self.calls.disconnect)(self.raw);
        }
    }
}

/// 没有 watchdog 就不执行任何可能阻塞的 I/O；断开前保持截止保护。
fn with_request_deadline<D>(
    connection_started: Instant,
    peer_pid: Option<u32>,
    start_deadline: impl FnOnce() -> Result<D, String>,
    serve_request: impl FnOnce(),
    disconnect: impl FnOnce(),
) {
    let Ok(deadline) = start_deadline() else {
        tracing::error!(
            event = "ocr_control_request_failed",
            stage = "deadline_start",
            error_type = "thread_spawn",
            peer_pid,
            elapsed_ms = crate::logging::elapsed_ms(connection_started),
            "截图控制请求计时器启动失败"
        );
        disconnect();
        return;
    };
    serve_request();
    disconnect();
    drop(deadline);
}

#[derive(Debug)]
enum DispatchFailure {
    ServiceClosed,
    ResponseTimeout,
}

fn dispatch_to_service(
    value: Value,
    span: tracing::Span,
    enqueue: impl FnOnce(Command) -> bool,
) -> Result<Value, DispatchFailure> {
    let (tx, rx) = mpsc::sync_channel(1);
    if !enqueue(Command::Pipe(value, tx, span)) {
        return Err(DispatchFailure::ServiceClosed);
    }
    rx.recv_timeout(Duration::from_secs(10))
        .map_err(|_| DispatchFailure::ResponseTimeout)
}

fn handle_request(
    pipe: &mut (impl Read + Write),
    peer_pid: Option<u32>,
    started: Instant,
    timed_out: impl Fn() -> bool,
    is_gui: impl FnOnce(u32) -> bool,
    dispatch: impl FnOnce(Value, tracing::Span) -> Result<Value, DispatchFailure>,
    flush: impl FnOnce() -> Result<(), u32>,
) {
    let RequestRead {
        bytes: request,
        terminated,
    } = read_request_line(pipe, started, &timed_out, peer_pid);
    if timed_out() {
        tracing::warn!(
            event = "ocr_control_request_failed",
            stage = "read_deadline",
            error_type = "timeout",
            peer_pid,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图控制消息读取超时"
        );
        return;
    }
    let mut diagnostic_id = crate::logging::new_operation_id();
    let mut command_kind = "invalid";
    let mut failure_stage = None;
    let response = if terminated {
        if let Ok(value) = serde_json::from_slice::<Value>(&request) {
            if let Some(id) = value["diagnostic_id"]
                .as_str()
                .filter(|id| valid_diagnostic_id(id))
            {
                id.clone_into(&mut diagnostic_id);
            }
            command_kind = diagnostic_command(value["command"].as_str());
            let span = crate::logging::operation_span_with_id(
                "snap_ocr_control",
                "request",
                &diagnostic_id,
            );
            let _entered = span.enter();
            // get-state 是主界面监督线程的无变化心跳轮询，仅进 DEBUG；失败仍走下方 WARN。
            if command_kind == "get-state" {
                tracing::debug!(
                    event = "ocr_control_request_started", request_id = %diagnostic_id, attempt = 1,
                    command = command_kind,
                    peer_pid,
                    "开始处理截图控制请求"
                );
            } else {
                tracing::info!(
                    event = "ocr_control_request_started", request_id = %diagnostic_id, attempt = 1,
                    command = command_kind,
                    peer_pid,
                    "开始处理截图控制请求"
                );
            }
            tracing::debug!(
                event = "ocr_control_request_received",
                command = command_kind,
                peer_pid,
                "截图控制请求已解码"
            );
            if matches!(
                command_kind,
                "attach-main-exe" | "check-updates"
            ) && !peer_pid.is_some_and(is_gui)
            {
                failure_stage = Some("peer_identity");
                json!({"ok":false,"error":"只接受本安装和登录会话的工具箱控制请求"})
            } else {
                match dispatch(value, span.clone()) {
                    Ok(response) => response,
                    Err(DispatchFailure::ResponseTimeout) => {
                        failure_stage = Some("service_response_timeout");
                        json!({"ok":false,"error":"截图服务响应超时"})
                    }
                    Err(DispatchFailure::ServiceClosed) => {
                        failure_stage = Some("service_dispatch");
                        json!({"ok":false,"error":"截图服务已关闭"})
                    }
                }
            }
        } else {
            failure_stage = Some("decode");
            json!({"ok":false,"error":"无效的控制消息"})
        }
    } else {
        failure_stage = Some("framing");
        json!({"ok":false,"error":"控制消息过长或未完成"})
    };
    let span =
        crate::logging::operation_span_with_id("snap_ocr_control", "request", &diagnostic_id);
    let _entered = span.enter();
    let mut response = response;
    response["diagnostic_id"] = json!(diagnostic_id);
    let mut delivered = false;
    match serde_json::to_vec(&response) {
        Ok(mut line) => {
            line.push(b'\n');
            if !timed_out() {
                match pipe.write_all(&line) {
                    Ok(()) => match flush() {
                        Ok(()) => delivered = true,
                        Err(error_code) => {
                            tracing::warn!(
                                event = "ocr_control_flush_failed",
                                stage = "flush",
                                error_code,
                                peer_pid,
                                elapsed_ms = crate::logging::elapsed_ms(started),
                                "截图控制响应刷新失败"
                            );
                            failure_stage = Some("flush");
                        }
                    },
                    Err(error) => {
                        tracing::warn!(
                            event = "ocr_control_write_failed",
                            stage = "write",
                            error_type = "io",
                            error_code = error.raw_os_error(),
                            peer_pid,
                            elapsed_ms = crate::logging::elapsed_ms(started),
                            "截图控制响应写入失败"
                        );
                        failure_stage = Some("write");
                    }
                }
            } else {
                failure_stage = Some("write_deadline");
            }
        }
        Err(_) => failure_stage = Some("encode"),
    }
    if delivered && response["ok"] == true && failure_stage.is_none() {
        if command_kind == "get-state" {
            tracing::debug!(
                event = "ocr_control_request_completed", request_id = %diagnostic_id, attempt = 1,
                command = command_kind,
                peer_pid,
                hotkey_available = response["hotkey_available"].as_bool(),
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图控制请求完成"
            );
        } else {
            tracing::info!(
                event = "ocr_control_request_completed", request_id = %diagnostic_id, attempt = 1,
                command = command_kind,
                peer_pid,
                hotkey_available = response["hotkey_available"].as_bool(),
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图控制请求完成"
            );
        }
    } else {
        tracing::warn!(
            event = "ocr_control_request_failed", request_id = %diagnostic_id, attempt = 1,
            command = command_kind,
            peer_pid,
            stage = failure_stage.unwrap_or("command"),
            delivered,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图控制请求未成功"
        );
    }
}

fn is_current_install_gui(pid: u32) -> bool {
    same_install_gui(
        pid,
        std::env::current_exe(),
        |pid| process_image(pid, &WINDOWS_PROCESS),
        |path| std::fs::canonicalize(path),
    )
}

fn same_install_gui(
    pid: u32,
    worker: std::io::Result<PathBuf>,
    image: impl FnOnce(u32) -> Option<PathBuf>,
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> bool {
    let Ok(worker) = worker else {
        return false;
    };
    let Ok(expected) =
        canonicalize(&worker.with_file_name(jchtools_foundation::app_identity::DESKTOP_EXE))
    else {
        return false;
    };
    image(pid).is_some_and(|actual| canonicalize(&actual).is_ok_and(|actual| actual == expected))
}

struct ProcessCalls {
    open: unsafe extern "system" fn(u32, i32, u32) -> HANDLE,
    image: unsafe extern "system" fn(HANDLE, u32, *mut u16, *mut u32) -> i32,
    close: unsafe extern "system" fn(HANDLE) -> i32,
    same_session: fn(&OwnedNativeHandle) -> bool,
}

const WINDOWS_PROCESS: ProcessCalls = ProcessCalls {
    open: OpenProcess,
    image: QueryFullProcessImageNameW,
    close: CloseHandle,
    same_session: |process| {
        use std::os::windows::io::BorrowedHandle;

        // SAFETY: 调用方在令牌验证期间持有从 OpenProcess 得到的有效句柄。
        let borrowed = unsafe { BorrowedHandle::borrow_raw(process.raw) };
        jchtools_foundation::process_identity::same_user_session(&borrowed).unwrap_or(false)
    },
};

fn process_image(pid: u32, calls: &ProcessCalls) -> Option<PathBuf> {
    // SAFETY: 参数均为标量；仅请求映像查询所需权限，句柄不可继承。
    let raw = unsafe { (calls.open)(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let process = OwnedNativeHandle {
        raw,
        close: calls.close,
    };
    if !(calls.same_session)(&process) {
        return None;
    }
    const MAX_PATH_UNITS: u32 = 32_768;
    let mut path = vec![0; MAX_PATH_UNITS as usize];
    let mut len = MAX_PATH_UNITS;
    // SAFETY: process 持有有效句柄，缓冲区可写且初始 len 为其容量。
    let queried = unsafe { (calls.image)(process.raw, 0, path.as_mut_ptr(), &raw mut len) };
    if queried == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&path[..len as usize])))
}

pub(super) fn diagnostic_command(command: Option<&str>) -> &'static str {
    match command {
        Some("ping") => "ping",
        Some("get-state") => "get-state",
        Some("open-settings") => "open-settings",
        Some("save-settings") => "save-settings",
        Some("save-copy-settings") => "save-copy-settings",
        Some("save-autostart") => "save-autostart",
        Some("attach-main-exe") => "attach-main-exe",
        Some("retry-load") => "retry-load",
        Some("capture") => "capture",
        Some("copy-capture") => "copy-capture",
        Some("cancel") => "cancel",
        Some("shutdown") => "shutdown",
        Some("check-updates") => "check-updates",
        _ => "unknown",
    }
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
