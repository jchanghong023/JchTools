//! 同安装、同会话的有界本地控制。只交换启动意图和状态，不传业务正文。
use super::{
    available_bytes, create_single_pipe, key, message, start_pipe_listener, verified_process, wide,
};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::{GetNamedPipeServerProcessId, SetNamedPipeHandleState, PIPE_NOWAIT},
        Threading::WaitForSingleObject,
    },
    UI::WindowsAndMessaging::AllowSetForegroundWindow,
};

const LIMIT: usize = 4096;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
pub enum ControlRequestError {
    NotSent(String),
    Indeterminate(String),
    Rejected(String),
}

impl ControlRequestError {
    fn reason(&self) -> &str {
        match self {
            Self::NotSent(reason) | Self::Indeterminate(reason) | Self::Rejected(reason) => reason,
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::NotSent(reason) | Self::Indeterminate(reason) | Self::Rejected(reason) => reason,
        }
    }
}

#[derive(Clone, Copy)]
pub enum ControlEndpoint {
    Foreground,
    Background,
}

impl ControlEndpoint {
    fn pipe_name(self, key: &str) -> String {
        let role = match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        };
        format!(r"\\.\pipe\{key}-{role}")
    }

    pub fn owns_pid(self, pid: u32) -> bool {
        self.owns_pid_with(pid, verified_process)
    }

    fn owns_pid_with<P>(
        self,
        pid: u32,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
    ) -> bool {
        verify(pid, matches!(self, Self::Background)).is_ok()
    }

    /// 发布唯一实例；无所有权的入口只能向现有实例发请求。
    pub fn claim(self) -> Result<Option<ControlListener>, String> {
        self.claim_with(key, |name, inbound| create_single_pipe(name, inbound))
            .map(|pipe| pipe.map(ControlListener))
    }

    fn claim_with<P>(
        self,
        key: impl FnOnce() -> Result<String, String>,
        create: impl FnOnce(&[u16], u32) -> io::Result<P>,
    ) -> Result<Option<P>, String> {
        let name = wide(&self.pipe_name(&key()?));
        claim_pipe(create(&name, 8192))
    }

    pub fn request(self, request: &str) -> Result<String, String> {
        self.request_with_timeout(request, RESPONSE_TIMEOUT)
    }

    pub fn activate(self, module: &str) -> Result<String, String> {
        // 首帧后的调用可能与后台冷启动并发。只在连接尚未建立时等待，不重放请求。
        self.request_with_timeout(module, Duration::from_secs(15))
    }

    pub fn request_with_timeout(self, request: &str, timeout: Duration) -> Result<String, String> {
        self.request_tracked_with_timeout(request, timeout).map_err(ControlRequestError::into_message)
    }

    /// Distinguishes before-send failures from ambiguous delivery and explicit negative replies.
    pub fn request_tracked(self, request: &str) -> Result<String, ControlRequestError> {
        self.request_tracked_with_timeout(request, RESPONSE_TIMEOUT)
    }

    fn request_tracked_with_timeout(self, request: &str, timeout: Duration) -> Result<String, ControlRequestError> {
        self.request_at_with(
            request,
            timeout,
            super::key,
            open_control,
            server_pid,
            verified_process,
            allow_foreground,
        )
    }

    /// `None` means the endpoint was absent before anything was sent. Busy, unrelated
    /// or incompatible peers are errors and never permission to launch a replacement.
    pub fn request_if_present(self, request: &str, timeout: Duration) -> Result<Option<String>, String> {
        self.request_if_present_with(
            request,
            timeout,
            super::key,
            open_control,
            server_pid,
            verified_process,
            allow_foreground,
        )
    }

    /// Treat a retiring background as absent only once the verified instance really exits.
    pub fn request_if_present_waiting_for_retirement(
        self,
        request: &str,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let deadline = Instant::now() + timeout;
        let mut owner = None;
        let reply = self.request_if_present_with(
            request,
            timeout,
            key,
            open_control,
            server_pid,
            |pid, background| {
                owner = Some(verified_process(pid, background)?);
                Ok(())
            },
            allow_foreground,
        )?;
        retirement_result(reply, || {
            let process = owner.ok_or("未核实正在退出的后台身份")?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: the handle holds the verified original process with SYNCHRONIZE access.
            match unsafe { WaitForSingleObject(process.as_raw_handle(), wait) } {
                WAIT_OBJECT_0 => Ok(()),
                WAIT_TIMEOUT => Err("原后台仍在安全收尾，请稍后重试".into()),
                _ => Err(message(io::Error::last_os_error())),
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn request_if_present_with<P, Q: ControlPipe>(
        self,
        request: &str,
        timeout: Duration,
        key: impl FnOnce() -> Result<String, String>,
        mut open: impl FnMut(&str) -> io::Result<Q>,
        server_pid: impl FnOnce(&Q) -> io::Result<u32>,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
        allow_foreground: impl FnOnce(u32),
    ) -> Result<Option<String>, String> {
        let name = self.pipe_name(&key()?);
        let deadline = Instant::now() + timeout;
        let mut pipe = match open(&name) {
            Ok(pipe) => pipe,
            Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.cast_signed()) => return Ok(None),
            // 在原监听器处理短请求时等待；已见到同名端点后，连接失败仍不是启动授权。
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed()) => {
                self.open_with(deadline, || open(&name))?
            }
            Err(error) => return Err(message(error)),
        };
        self.send_connected_with(&mut pipe, request, deadline, server_pid, verify, allow_foreground)
            .map(Some)
            .map_err(ControlRequestError::into_message)
    }

    pub(super) fn maintenance_at(
        self, running: &std::path::Path, expected_pid: u32, request: &str, timeout: Duration,
    ) -> Result<String, String> {
        self.request_at(request, timeout, || super::key_at(running), |pid, _| {
            maintenance_verifier(pid, expected_pid, |pid| {
                super::maintenance::background_at(pid, running)
            })
        })
    }

    fn request_at(
        self, request: &str, timeout: Duration,
        key: impl FnOnce() -> Result<String, String>,
        verify: impl FnOnce(u32, bool) -> Result<std::os::windows::io::OwnedHandle, String>,
    ) -> Result<String, String> {
        self.request_at_with(
            request,
            timeout,
            key,
            open_control,
            server_pid,
            verify,
            allow_foreground,
        )
        .map_err(ControlRequestError::into_message)
    }

    #[allow(clippy::too_many_arguments)]
    fn request_at_with<P, Q: ControlPipe>(
        self,
        request: &str,
        timeout: Duration,
        key: impl FnOnce() -> Result<String, String>,
        mut open: impl FnMut(&str) -> io::Result<Q>,
        server_pid: impl FnOnce(&Q) -> io::Result<u32>,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
        allow_foreground: impl FnOnce(u32),
    ) -> Result<String, ControlRequestError> {
        let span =
            tracing::info_span!("local_control", request_id = %crate::logging::new_operation_id());
        let _entered = span.enter();
        tracing::debug!("开始连接本地控制");
        let result = (|| {
            let deadline = Instant::now() + timeout;
            let name = self.pipe_name(&key().map_err(ControlRequestError::NotSent)?);
            let mut pipe = self.open_with(deadline, || open(&name))
                .map_err(ControlRequestError::NotSent)?;
            self.send_connected_with(&mut pipe, request, deadline, server_pid, verify, allow_foreground)
        })();
        match &result {
            Ok(_) => tracing::debug!("本地控制请求完成"),
            Err(error) => tracing::warn!(error = %crate::logging::safe_error(error.reason()), "本地控制请求失败"),
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn send_connected_with<P, Q: ControlPipe>(
        self,
        pipe: &mut Q,
        request: &str,
        deadline: Instant,
        server_pid: impl FnOnce(&Q) -> io::Result<u32>,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
        allow_foreground: impl FnOnce(u32),
    ) -> Result<String, ControlRequestError> {
        let pid = server_pid(pipe);
        self.request_connected(pipe, request, deadline, pid, verify, allow_foreground)
    }

    fn request_connected<P>(
        self,
        pipe: &mut impl ControlPipe,
        request: &str,
        deadline: Instant,
        pid: io::Result<u32>,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
        allow_foreground: impl FnOnce(u32),
    ) -> Result<String, ControlRequestError> {
        let pid = pid.map_err(|error| ControlRequestError::NotSent(message(error)))?;
        let _owner = verify(pid, matches!(self, Self::Background))
            .map_err(ControlRequestError::NotSent)?;
        if matches!(self, Self::Foreground) {
            allow_foreground(pid);
        }
        validate_frame(request).map_err(ControlRequestError::NotSent)?;
        write_valid_frame(pipe, request).map_err(ControlRequestError::Indeterminate)?;
        let mut response = read_frame(pipe, deadline).map_err(ControlRequestError::Indeterminate)?;
        // 收到响应后关闭连接，服务端方可复位同一个实例。
        match response.as_bytes().first() {
            Some(b'+') => {
                response.remove(0);
                Ok(response)
            }
            Some(b'-') => {
                response.remove(0);
                Err(ControlRequestError::Rejected(response))
            }
            _ => Err(ControlRequestError::Indeterminate("本地控制响应格式无效".into())),
        }
    }

    fn open_with<P>(
        self,
        deadline: Instant,
        open: impl FnMut() -> io::Result<P>,
    ) -> Result<P, String> {
        self.open_with_clock(deadline, Instant::now, std::thread::sleep, open)
    }

    fn open_with_clock<P>(
        self,
        deadline: Instant,
        mut now: impl FnMut() -> Instant,
        mut wait: impl FnMut(Duration),
        mut open: impl FnMut() -> io::Result<P>,
    ) -> Result<P, String> {
        loop {
            match open() {
                Ok(pipe) => return Ok(pipe),
                Err(error)
                    if (error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed())
                        || (matches!(self, Self::Background)
                            && error.raw_os_error()
                                == Some(ERROR_FILE_NOT_FOUND.cast_signed())))
                        && now() < deadline =>
                {
                    wait(Duration::from_millis(15));
                }
                Err(error) => return Err(message(error)),
            }
        }
    }
}

fn retirement_result(
    reply: Option<String>,
    wait: impl FnOnce() -> Result<(), String>,
) -> Result<Option<String>, String> {
    if reply.as_deref() == Some(crate::background_runtime::RETIRING_REPLY) {
        wait()?;
        return Ok(None);
    }
    Ok(reply)
}

fn open_control(name: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)
}

fn allow_foreground(pid: u32) {
    // SAFETY: PID 已通过实际连接与安装身份核验。
    unsafe { AllowSetForegroundWindow(pid) };
}

fn maintenance_verifier<P>(
    pid: u32,
    expected_pid: u32,
    verify: impl FnOnce(u32) -> Result<P, String>,
) -> Result<P, String> {
    if pid != expected_pid {
        return Err("后台代次已经改变；未提交维护请求".into());
    }
    verify(pid)
}

fn claim_pipe<P>(created: io::Result<P>) -> Result<Option<P>, String> {
    match created {
        Ok(pipe) => Ok(Some(pipe)),
        // Windows 会把已达到上限的同名单实例管道报告为忙碌。
        Err(error)
            if matches!(
                error.raw_os_error().map(i32::cast_unsigned),
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(message(error)),
    }
}

fn server_pid(pipe: &File) -> io::Result<u32> {
    server_pid_query(
        pipe.as_raw_handle(),
        |handle, pid| {
            // SAFETY: 客户端管道有效，pid 是可写 DWORD。
            unsafe { GetNamedPipeServerProcessId(handle, pid) != 0 }
        },
        io::Error::last_os_error,
    )
}

fn server_pid_query(
    handle: HANDLE,
    query: impl FnOnce(HANDLE, *mut u32) -> bool,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<u32> {
    let mut pid = 0;
    if !query(handle, &raw mut pid) {
        return Err(last_error());
    }
    Ok(pid)
}

fn verify_control_process<P>(
    pid: u32,
    client: bool,
    verify: impl FnOnce(u32, bool) -> Result<P, String>,
    helper: impl FnOnce(u32) -> Result<P, String>,
) -> Result<P, String> {
    verify(pid, client).or_else(|error| {
        // The verified maintenance copy is eligible only as a foreground requester.
        if client { Err(error) } else { helper(pid) }
    })
}

pub struct ControlListener(File);

pub struct ScopedControlListener {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for ScopedControlListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

impl ControlListener {
    /// Publish control only while the owning event loop is alive.
    pub fn start_scoped(
        self,
        mut handle: impl FnMut(String) -> Result<String, String> + Send + 'static,
    ) -> Result<ScopedControlListener, String> {
        let mode = PIPE_NOWAIT;
        // SAFETY: the owned server pipe and the mode pointer are valid.
        if unsafe { SetNamedPipeHandleState(self.0.as_raw_handle(), &raw const mode, std::ptr::null(), std::ptr::null()) } == 0 {
            return Err(message(io::Error::last_os_error()));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let closing = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("foreground-control".into())
            .spawn(move || {
                let pipe = self.0;
                super::run_scoped_pipe_listener(pipe, &closing, |pipe, pid| {
                    serve_native_peer(&mut ScopedPipe { pipe, stop: &closing }, pid, &mut handle);
                });
            })
            .map_err(message)?;
        Ok(ScopedControlListener { stop, worker: Some(worker) })
    }
    pub fn start(
        self,
        handle: impl FnMut(String) -> Result<String, String> + Send + 'static,
    ) -> Result<(), String> {
        self.start_with(move || handle)
    }

    /// Initializes handler state on the control thread, before accepting the first request.
    pub fn start_with<H: FnMut(String) -> Result<String, String>>(
        self,
        initialize: impl FnOnce() -> H + Send + 'static,
    ) -> Result<(), String> {
        start_pipe_listener(self.0, "local-control", move || {
            let mut handle = initialize();
            move |pipe: &mut File, pid| serve_native_peer(pipe, pid, &mut handle)
        })
    }
}

fn serve_native_peer(
    pipe: &mut impl ControlPipe,
    pid: u32,
    handle: impl FnOnce(String) -> Result<String, String>,
) {
    serve_peer(pipe, pid, |pid, client| {
        verify_control_process(
            pid,
            client,
            verified_process,
            super::maintenance::helper_process,
        )
    }, handle);
}

fn serve_peer<P>(
    pipe: &mut impl ControlPipe,
    pid: u32,
    verify: impl Fn(u32, bool) -> Result<P, String>,
    handle: impl FnOnce(String) -> Result<String, String>,
) {
    let Ok(_owner) = verify(pid, false).or_else(|_| verify(pid, true)) else {
        tracing::warn!(peer_pid = pid, "拒绝不同安装或会话的本地控制请求");
        return;
    };
    let result = read_frame(pipe, Instant::now() + RESPONSE_TIMEOUT).and_then(handle);
    let reply = match result {
        Ok(reply) => format!("+{reply}"),
        Err(error) => format!("-{error}"),
    };
    if write_frame(pipe, &reply).is_ok() {
        // 客户端读完即关闭；恶意或故障对端不能永久占用监听器。
        let _ = read_frame(pipe, Instant::now() + RESPONSE_TIMEOUT);
    }
}

fn validate_frame(frame: &str) -> Result<(), String> {
    if frame.contains('\n') || frame.len() >= LIMIT {
        return Err("本地控制消息格式无效".into());
    }
    Ok(())
}

fn write_frame(pipe: &mut impl Write, frame: &str) -> Result<(), String> {
    validate_frame(frame)?;
    write_valid_frame(pipe, frame)
}

fn write_valid_frame(pipe: &mut impl Write, frame: &str) -> Result<(), String> {
    let mut buffer = frame.as_bytes().to_vec();
    buffer.push(b'\n');
    pipe.write_all(&buffer).map_err(message)
}

trait ControlPipe: Write {
    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>>;
}

struct ScopedPipe<'a> {
    pipe: &'a mut File,
    stop: &'a AtomicBool,
}

impl Write for ScopedPipe<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pipe.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

impl ControlPipe for ScopedPipe<'_> {
    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "前台控制已关闭"));
        }
        self.pipe.read_available(buffer)
    }
}

impl ControlPipe for File {
    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        let available = available_bytes(self)?;
        read_available_bytes(self, buffer, available)
    }
}

fn read_available_bytes(
    reader: &mut impl Read,
    buffer: &mut [u8],
    available: usize,
) -> io::Result<Option<usize>> {
    if available == 0 {
        return Ok(None);
    }
    let limit = buffer.len().min(available);
    reader.read(&mut buffer[..limit]).map(Some)
}

fn read_frame(pipe: &mut impl ControlPipe, deadline: Instant) -> Result<String, String> {
    read_frame_with(deadline, |buffer| pipe.read_available(buffer))
}

fn read_frame_with(
    deadline: Instant,
    mut read_available: impl FnMut(&mut [u8]) -> io::Result<Option<usize>>,
) -> Result<String, String> {
    let mut result = Vec::new();
    let mut buffer = [0; LIMIT];
    while Instant::now() < deadline {
        let remaining = LIMIT - result.len();
        let Some(count) = read_available(&mut buffer[..remaining]).map_err(message)? else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let incoming = &buffer[..count];
        if let Some(terminator) = incoming.iter().position(|&byte| byte == b'\n') {
            if terminator + 1 != count {
                return Err("本地控制消息格式无效".into());
            }
            result.extend_from_slice(&incoming[..terminator]);
            return String::from_utf8(result).map_err(message);
        }
        result.extend_from_slice(incoming);
        if result.len() == LIMIT || count == 0 {
            return Err("本地控制消息不完整或超限".into());
        }
    }
    Err("等待本地控制响应超时".into())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::app_exit::{
        create_single_pipe_with,
        tests::{PipeBytes, GUI_PID, PROCESS_FIXTURE, WORKER_PID, WRONG_SESSION_PID},
        INVALID_HANDLE_VALUE,
    };
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    impl ControlPipe for PipeBytes<'_> {
        fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
            self.read(buffer).map(Some)
        }
    }

    #[test]
    fn read_frame_reassembles_fragmented_utf8_and_accepts_exact_limit() {
        let deadline = Instant::now() + Duration::from_secs(3);
        let frame = format!("{}\n", "界".repeat((LIMIT - 1) / 3));
        assert_eq!(frame.len(), LIMIT);
        let mut input = io::Cursor::new(frame.as_bytes());
        let mut available = false;
        let result = read_frame_with(deadline, |buffer| {
            if !std::mem::replace(&mut available, true) {
                return Ok(None);
            }
            let count = buffer.len().min(1024);
            input.read(&mut buffer[..count]).map(Some)
        });
        assert_eq!(result.as_deref(), Ok(&frame[..LIMIT - 1]));
    }

    #[test]
    fn read_frame_rejects_invalid_encoding_missing_terminator_and_disconnect() {
        let read = |bytes: &[u8]| {
            let mut input = io::Cursor::new(bytes);
            read_frame_with(Instant::now() + Duration::from_secs(3), |buffer| {
                input.read(buffer).map(Some)
            })
        };
        assert!(read(b"\xff\n").is_err_and(|error| error.starts_with("退出通信失败")));
        for bytes in [&b"first\nsecond\n"[..], &b"first\ntrailing"[..]] {
            assert_eq!(read(bytes), Err("本地控制消息格式无效".into()));
        }
        for bytes in [&[b'x'; LIMIT][..], &b"missing newline"[..]] {
            assert_eq!(read(bytes), Err("本地控制消息不完整或超限".into()));
        }
        let disconnected = read_frame_with(Instant::now() + Duration::from_secs(3), |_| {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "peer disconnected",
            ))
        });
        assert_eq!(disconnected, Err(message("peer disconnected")));
        assert_eq!(
            read_frame_with(Instant::now(), |_| panic!("已超时不得读取")),
            Err("等待本地控制响应超时".into())
        );
    }

    #[test]
    fn write_frame_appends_newline_and_rejects_decorated_frames() {
        let mut pipe = Vec::new();
        write_frame(&mut pipe, "ping").unwrap();
        assert!(write_frame(&mut pipe, "bad\nframe").is_err());
        assert!(write_frame(&mut pipe, &"x".repeat(LIMIT)).is_err());
        assert_eq!(pipe, b"ping\n", "无效消息不能写出部分字节");
        pipe.clear();
        let max = "x".repeat(LIMIT - 1);
        write_frame(&mut pipe, &max).unwrap();
        assert_eq!(pipe.strip_suffix(b"\n"), Some(max.as_bytes()));
    }

    #[test]
    fn opening_a_cold_background_can_wait_but_missing_foreground_and_denied_access_fail() {
        let not_found = ERROR_FILE_NOT_FOUND.cast_signed();
        let busy = ERROR_PIPE_BUSY.cast_signed();
        let denied = ERROR_ACCESS_DENIED.cast_signed();
        let base = Instant::now();
        let deadline = base + Duration::from_secs(3);
        let now = Cell::new(base);
        let waits = RefCell::new(Vec::new());
        let mut background = [
            Err(io::Error::from_raw_os_error(not_found)),
            Err(io::Error::from_raw_os_error(busy)),
            Ok("connected"),
        ]
        .into_iter();
        assert_eq!(
            ControlEndpoint::Background.open_with_clock(
                deadline,
                || now.get(),
                |duration| {
                    waits.borrow_mut().push(duration);
                    now.set(now.get() + duration);
                },
                || background.next().unwrap(),
            ),
            Ok("connected"),
        );
        assert_eq!(
            *waits.borrow(),
            [Duration::from_millis(15), Duration::from_millis(15)]
        );

        for (endpoint, status) in [
            (ControlEndpoint::Foreground, not_found),
            (ControlEndpoint::Background, denied),
        ] {
            let mut first = Some(io::Error::from_raw_os_error(status));
            let waited = Cell::new(false);
            let result = endpoint.open_with_clock(
                deadline,
                || now.get(),
                |_| waited.set(true),
                || Err::<&str, _>(first.take().expect("不可重试的错误必须直接返回")),
            );
            assert_eq!(result, Err(message(io::Error::from_raw_os_error(status))));
            assert!(!waited.get(), "不可重试的错误不能等待");
        }

        let mut first = Some(io::Error::from_raw_os_error(busy));
        let result = ControlEndpoint::Background.open_with(Instant::now(), || {
            Err::<&str, _>(first.take().expect("不能在截止时间后重试"))
        });
        assert_eq!(result, Err(message(io::Error::from_raw_os_error(busy))));
    }

    #[test]
    fn control_roles_and_installations_have_distinct_pipe_names() {
        let key = "jchtools-exit-123";
        let foreground = ControlEndpoint::Foreground.pipe_name(key);
        let background = ControlEndpoint::Background.pipe_name(key);
        assert_eq!(foreground, r"\\.\pipe\jchtools-exit-123-foreground");
        assert_eq!(background, r"\\.\pipe\jchtools-exit-123-background");
        assert_ne!(
            foreground,
            ControlEndpoint::Foreground.pipe_name("jchtools-exit-456")
        );
    }

    // P-18：首个窗口还没有启动监听时，后续入口也只能转发。
    #[test]
    fn duplicate_claim_uses_existing_endpoint_but_other_failures_are_reported() {
        use std::rc::{Rc, Weak};
        let name = wide(&ControlEndpoint::Foreground.pipe_name("test-control"));
        let mut published = Weak::new();
        let mut create = |duplicate_error: u32| {
            let occupied = published.upgrade().is_some();
            create_single_pipe_with(
                &name,
                8192,
                |_, _, _, _, _, _, _, _| {
                    if occupied {
                        INVALID_HANDLE_VALUE
                    } else {
                        std::ptr::dangling_mut()
                    }
                },
                || io::Error::from_raw_os_error(duplicate_error.cast_signed()),
                |_| {
                    let pipe = Rc::new(());
                    published = Rc::downgrade(&pipe);
                    pipe
                },
            )
        };
        let first = claim_pipe(create(ERROR_ACCESS_DENIED)).unwrap().unwrap();
        for status in [ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY] {
            assert!(claim_pipe(create(status)).unwrap().is_none());
        }
        assert_eq!(
            claim_pipe(create(ERROR_FILE_NOT_FOUND)),
            Err(message(io::Error::from_raw_os_error(
                ERROR_FILE_NOT_FOUND.cast_signed()
            )))
        );
        drop(first);
        assert!(claim_pipe(create(ERROR_PIPE_BUSY)).unwrap().is_some());
    }

    #[test]
    fn client_and_listener_exchange_one_verified_request_and_preserve_error_text() {
        for (request, pid, status) in [
            ("bring-to-front", GUI_PID, Ok("窗口已激活")),
            ("launch", WORKER_PID, Err("-模块暂不可用")),
        ] {
            let mut client = PipeBytes::new(b"+\n");
            let foreground = std::cell::Cell::new(false);
            assert_eq!(
                ControlEndpoint::Foreground.request_connected(
                    &mut client,
                    request,
                    Instant::now() + RESPONSE_TIMEOUT,
                    Ok(GUI_PID),
                    |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                    |pid| {
                        assert_eq!(pid, GUI_PID);
                        foreground.set(true);
                    },
                ),
                Ok(String::new())
            );
            assert!(foreground.get(), "已核验的前台应能获得前台切换权");

            let mut server = PipeBytes::new(&client.outbound);
            serve_peer(
                &mut server,
                pid,
                |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                |actual| {
                    assert_eq!(actual, request);
                    status.map(str::to_owned).map_err(str::to_owned)
                },
            );
            let mut response = PipeBytes::new(&server.outbound);
            let result = ControlEndpoint::Background.request_connected(
                &mut response,
                request,
                Instant::now() + RESPONSE_TIMEOUT,
                Ok(WORKER_PID),
                |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                |_| panic!("后台请求不能授予前台切换权"),
            );
            assert_eq!(result, status.map(str::to_owned).map_err(|reason| {
                ControlRequestError::Rejected(reason.into())
            }));
        }
    }

    #[test]
    fn client_sends_nothing_to_unknown_wrong_role_or_different_session_peers() {
        for pid in [
            Err(io::Error::other("unknown peer")),
            Ok(WORKER_PID),
            Ok(WRONG_SESSION_PID),
        ] {
            let expected = if pid.is_err() {
                message("unknown peer")
            } else {
                "不属于当前安装或登录用户".into()
            };
            let mut pipe = PipeBytes::new(b"+should not be received\n");
            let result = ControlEndpoint::Foreground.request_connected(
                &mut pipe,
                "activate",
                Instant::now() + RESPONSE_TIMEOUT,
                pid,
                |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                |_| panic!("未经核验不得授予切换权"),
            );
            assert_eq!(result, Err(ControlRequestError::NotSent(expected)));
            assert!(pipe.outbound.is_empty());
        }
    }

    #[test]
    fn listener_never_dispatches_requests_from_unverified_peers_or_invalid_frames() {
        let mut pipe = PipeBytes::new(b"activate\n");
        serve_peer(
            &mut pipe,
            WRONG_SESSION_PID,
            |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
            |_| panic!("未经核验不得处理请求"),
        );
        assert!(pipe.outbound.is_empty());

        let mut pipe = PipeBytes::new(b"first\nextra\n");
        serve_peer(
            &mut pipe,
            GUI_PID,
            |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
            |_| panic!("非法消息不得执行"),
        );
        assert_eq!(pipe.outbound, "-本地控制消息格式无效\n".as_bytes());
    }

    #[test]
    fn client_rejects_invalid_request_and_unframed_response() {
        for (request, response, expected, sent) in [
            (
                "bad\nrequest",
                &b"+ignored\n"[..],
                "本地控制消息格式无效",
                &b""[..],
            ),
            (
                "activate",
                &b"no status marker\n"[..],
                "本地控制响应格式无效",
                &b"activate\n"[..],
            ),
        ] {
            let mut pipe = PipeBytes::new(response);
            let result = ControlEndpoint::Background.request_connected(
                &mut pipe,
                request,
                Instant::now() + RESPONSE_TIMEOUT,
                Ok(WORKER_PID),
                |pid, role| PROCESS_FIXTURE.verified_process(pid, role),
                |_| panic!("后台请求不能授予前台切换权"),
            );
            assert_eq!(result, Err(match request {
                "activate" => ControlRequestError::Indeterminate(expected.into()),
                _ => ControlRequestError::NotSent(expected.into()),
            }));
            assert_eq!(pipe.outbound, sent);
        }
    }

    struct RecordingPipe<'a> {
        inbound: io::Cursor<&'a [u8]>,
        outbound: Rc<RefCell<Vec<u8>>>,
    }

    impl<'a> RecordingPipe<'a> {
        fn new(input: &'a [u8], outbound: Rc<RefCell<Vec<u8>>>) -> Self {
            Self {
                inbound: io::Cursor::new(input),
                outbound,
            }
        }
    }

    impl Read for RecordingPipe<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.inbound.read(buffer)
        }
    }

    impl Write for RecordingPipe<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.outbound.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl ControlPipe for RecordingPipe<'_> {
        fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
            self.read(buffer).map(Some)
        }
    }

    struct HeldProcess(Rc<Cell<bool>>);

    impl Drop for HeldProcess {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[test]
    fn ownership_and_claims_use_the_requested_role_and_key() {
        let calls = RefCell::new(Vec::new());
        assert!(ControlEndpoint::Background.owns_pid_with(GUI_PID, |pid, role| {
            calls.borrow_mut().push((pid, role));
            Ok(())
        }));
        assert!(!ControlEndpoint::Foreground.owns_pid_with(
            WORKER_PID,
            |pid, role| -> Result<(), String> {
                calls.borrow_mut().push((pid, role));
                Err("not owned".into())
            }
        ));
        assert_eq!(*calls.borrow(), [(GUI_PID, true), (WORKER_PID, false)]);

        let seen = RefCell::new(Vec::new());
        let first = ControlEndpoint::Foreground
            .claim_with(
                || {
                    seen.borrow_mut().push("key");
                    Ok("key-1".into())
                },
                |name, inbound| {
                    seen.borrow_mut().push("create");
                    assert_eq!(name, wide(r"\\.\pipe\key-1-foreground").as_slice());
                    assert_eq!(inbound, 8192);
                    Ok("created")
                },
            )
            .unwrap();
        assert_eq!(first, Some("created"));
        assert_eq!(*seen.borrow(), ["key", "create"]);

        let error = ControlEndpoint::Foreground
            .claim_with::<&str>(
                || Err("no key".into()),
                |_, _| panic!("密钥失败不得创建管道"),
            )
            .unwrap_err();
        assert_eq!(error, "no key");
        let error = ControlEndpoint::Background
            .claim_with::<&str>(
                || Ok("key-1".into()),
                |_, _| Err(io::Error::other("create failed")),
            )
            .unwrap_err();
        assert_eq!(error, message("create failed"));
        let duplicate = ControlEndpoint::Background
            .claim_with::<&str>(
                || Ok("key-1".into()),
                |_, _| Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed())),
            )
            .unwrap();
        assert_eq!(duplicate, None);
    }

    #[test]
    fn request_at_verifies_identity_and_timeout_before_or_after_writing() {
        let outbound = Rc::new(RefCell::new(Vec::new()));
        let opened = RefCell::new(String::new());
        let allowed: Cell<Option<u32>> = Cell::new(None);
        let owner = Rc::new(Cell::new(false));
        let owner_for_verify = Rc::clone(&owner);
        let result = ControlEndpoint::Foreground.request_at_with(
            "activate",
            Duration::from_secs(3),
            || Ok("k".into()),
            |name| {
                *opened.borrow_mut() = name.to_owned();
                Ok(RecordingPipe::new(b"+ready\n", Rc::clone(&outbound)))
            },
            |_| Ok(GUI_PID),
            |pid, role| -> Result<HeldProcess, String> {
                assert_eq!((pid, role), (GUI_PID, false));
                Ok(HeldProcess(owner_for_verify))
            },
            |pid| allowed.set(Some(pid)),
        );
        assert_eq!(result, Ok("ready".into()));
        assert_eq!(opened.borrow().as_str(), r"\\.\pipe\k-foreground");
        assert_eq!(allowed.get(), Some(GUI_PID));
        assert_eq!(*outbound.borrow(), b"activate\n");
        assert!(owner.get(), "核验句柄在请求结束后释放");

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let result = ControlEndpoint::Background.request_at_with(
            "launch",
            Duration::from_secs(3),
            || Ok("k".into()),
            |name| {
                assert_eq!(name, r"\\.\pipe\k-background");
                Ok(RecordingPipe::new(b"+ok\n", Rc::clone(&outbound)))
            },
            |_| Ok(WORKER_PID),
            |pid, role| -> Result<(), String> {
                assert_eq!((pid, role), (WORKER_PID, true));
                Ok(())
            },
            |_| panic!("后台不得授予前台切换权"),
        );
        assert_eq!(result, Ok("ok".into()));
        assert_eq!(*outbound.borrow(), b"launch\n");

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let allowed = Cell::new(false);
        let result = ControlEndpoint::Foreground.request_at_with(
            "activate",
            Duration::from_secs(3),
            || Ok("k".into()),
            |_| Ok(RecordingPipe::new(b"+bad\n", Rc::clone(&outbound))),
            |_| Ok(GUI_PID),
            |pid, role| -> Result<(), String> {
                assert_eq!((pid, role), (GUI_PID, false));
                Err("不属于当前安装或登录用户".into())
            },
            |_| allowed.set(true),
        );
        assert_eq!(result, Err(ControlRequestError::NotSent("不属于当前安装或登录用户".into())));
        assert!(outbound.borrow().is_empty());
        assert!(!allowed.get());

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let verified = Cell::new(false);
        let error = ControlEndpoint::Background.request_at_with(
            "status",
            Duration::from_secs(3),
            || Ok("k".into()),
            |_| Ok(RecordingPipe::new(b"+ok\n", Rc::clone(&outbound))),
            |_| Err(io::Error::other("unknown peer")),
            |_, _| -> Result<(), String> {
                verified.set(true);
                Ok(())
            },
            |_| panic!("未核验不得授予切换权"),
        )
        .unwrap_err();
        assert_eq!(error, ControlRequestError::NotSent(message("unknown peer")));
        assert!(!verified.get());
        assert!(outbound.borrow().is_empty());

        let called = Cell::new(false);
        let error = ControlEndpoint::Foreground
            .request_at_with(
                "activate",
                Duration::from_secs(3),
                || Err("no key".into()),
                |_| {
                    called.set(true);
                    Ok(RecordingPipe::new(
                        b"+ok\n",
                        Rc::new(RefCell::new(Vec::new())),
                    ))
                },
                |_| Ok(GUI_PID),
                |_, _| -> Result<(), String> { Ok(()) },
                |_| panic!("未连接不得授予切换权"),
            )
            .unwrap_err();
        assert_eq!(error, ControlRequestError::NotSent("no key".into()));
        assert!(!called.get());

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let result = ControlEndpoint::Background.request_at_with(
            "ping",
            Duration::ZERO,
            || Ok("k".into()),
            |_| Ok(RecordingPipe::new(b"", Rc::clone(&outbound))),
            |_| Ok(WORKER_PID),
            |pid, role| -> Result<(), String> {
                assert_eq!((pid, role), (WORKER_PID, true));
                Ok(())
            },
            |_| panic!("后台不得授予前台切换权"),
        );
        assert_eq!(result, Err(ControlRequestError::Indeterminate("等待本地控制响应超时".into())));
        assert_eq!(*outbound.borrow(), b"ping\n");
    }

    #[test]
    fn request_if_present_distinguishes_absent_busy_denied_and_bad_peers() {
        let opened = Cell::new(0);
        let queried = Cell::new(false);
        let result = ControlEndpoint::Foreground
            .request_if_present_with::<(), RecordingPipe<'static>>(
                "activate",
                Duration::from_millis(10),
                || Ok("k".into()),
                |name| {
                    assert_eq!(name, r"\\.\pipe\k-foreground");
                    opened.set(opened.get() + 1);
                    Err(io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND.cast_signed()))
                },
                |_| {
                    queried.set(true);
                    Ok(GUI_PID)
                },
                |_, _| {
                    queried.set(true);
                    Ok(())
                },
                |_| panic!("缺失端点不得授予切换权"),
            )
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(opened.get(), 1);
        assert!(!queried.get());

        let result = ControlEndpoint::Background
            .request_if_present_with::<(), RecordingPipe<'static>>(
                "status",
                Duration::from_millis(10),
                || Ok("k".into()),
                |_| Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed())),
                |_| panic!("拒绝访问不得查询 PID"),
                |_, _| panic!("拒绝访问不得核验"),
                |_| panic!("拒绝访问不得授权"),
            )
            .unwrap_err();
        assert_eq!(
            result,
            message(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed()))
        );

        let opened = Cell::new(0);
        let result = ControlEndpoint::Background
            .request_if_present_with::<(), RecordingPipe<'static>>(
                "status",
                Duration::ZERO,
                || Ok("k".into()),
                |_| {
                    opened.set(opened.get() + 1);
                    Err(io::Error::from_raw_os_error(ERROR_PIPE_BUSY.cast_signed()))
                },
                |_| panic!("忙碌端点不得查询 PID"),
                |_, _| panic!("忙碌端点不得核验"),
                |_| panic!("忙碌端点不得授权"),
            )
            .unwrap_err();
        assert_eq!(
            result,
            message(io::Error::from_raw_os_error(ERROR_PIPE_BUSY.cast_signed()))
        );
        assert_eq!(opened.get(), 2);

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let result = ControlEndpoint::Background
            .request_if_present_with(
                "status",
                Duration::from_millis(100),
                || Ok("k".into()),
                |name| {
                    assert_eq!(name, r"\\.\pipe\k-background");
                    Ok(RecordingPipe::new(b"+running\n", Rc::clone(&outbound)))
                },
                |_| Ok(WORKER_PID),
                |pid, role| -> Result<(), String> {
                    assert_eq!((pid, role), (WORKER_PID, true));
                    Ok(())
                },
                |_| panic!("后台请求不得授予前台切换权"),
            )
            .unwrap();
        assert_eq!(result, Some("running".into()));
        assert_eq!(*outbound.borrow(), b"status\n");

        let outbound = Rc::new(RefCell::new(Vec::new()));
        let result = ControlEndpoint::Foreground
            .request_if_present_with(
                "activate",
                Duration::from_millis(100),
                || Ok("k".into()),
                |_| Ok(RecordingPipe::new(b"+ok\n", Rc::clone(&outbound))),
                |_| Ok(GUI_PID),
                |pid, role| -> Result<(), String> {
                    assert_eq!((pid, role), (GUI_PID, false));
                    Err("不属于当前安装或登录用户".into())
                },
                |_| panic!("未核验不得授予切换权"),
            )
            .unwrap_err();
        assert_eq!(result, "不属于当前安装或登录用户");
        assert!(outbound.borrow().is_empty());
    }

    #[test]
    fn control_verifier_only_falls_back_to_maintenance_for_foreground() {
        assert_eq!(
            verify_control_process(
                44,
                true,
                |pid, role| {
                    assert_eq!((pid, role), (44, true));
                    Ok(7)
                },
                |_| panic!("后台客户端不得回退维护程序"),
            ),
            Ok(7)
        );
        assert_eq!(
            verify_control_process(
                44,
                true,
                |pid, role| {
                    assert_eq!((pid, role), (44, true));
                    Err::<i32, String>("not verified".into())
                },
                |_| panic!("后台客户端不得回退维护程序"),
            ),
            Err("not verified".into())
        );
        assert_eq!(
            verify_control_process(
                44,
                false,
                |pid, role| -> Result<i32, String> {
                    assert_eq!((pid, role), (44, false));
                    Err("not verified".into())
                },
                |pid| {
                    assert_eq!(pid, 44);
                    Ok(9)
                },
            ),
            Ok(9)
        );
        assert_eq!(
            verify_control_process::<i32>(
                44,
                false,
                |_, _| Err("first".into()),
                |_| Err("helper".into()),
            ),
            Err("helper".into())
        );
        assert_eq!(
            maintenance_verifier::<()>(42, 43, |_| panic!("代次不符不得核验进程")).unwrap_err(),
            "后台代次已经改变；未提交维护请求"
        );
        assert_eq!(
            maintenance_verifier(43, 43, |pid| {
                assert_eq!(pid, 43);
                Ok("owner")
            }),
            Ok("owner")
        );
    }

    #[test]
    fn native_pid_query_and_frame_helpers_preserve_bounds_and_errors() {
        let seen = Cell::new(None::<windows_sys::Win32::Foundation::HANDLE>);
        let pid = server_pid_query(
            std::ptr::dangling_mut(),
            |handle, output| {
                seen.set(Some(handle));
                assert!(!output.is_null());
                // SAFETY: server_pid_query 传入有效的栈上输出指针。
                unsafe { output.write(987) };
                true
            },
            || panic!("查询成功不得读取系统错误"),
        )
        .unwrap();
        assert_eq!(pid, 987);
        assert_eq!(
            seen.get(),
            Some(std::ptr::dangling_mut::<std::ffi::c_void>())
        );
        let error = server_pid_query(
            std::ptr::dangling_mut(),
            |_, _| false,
            || io::Error::from_raw_os_error(5),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));

        let mut reader = io::Cursor::new(&b"abcdef"[..]);
        let mut buffer = [0_u8; 4];
        assert_eq!(
            read_available_bytes(&mut reader, &mut buffer, 0).unwrap(),
            None
        );
        assert_eq!(reader.position(), 0);
        assert_eq!(
            read_available_bytes(&mut reader, &mut buffer, 2).unwrap(),
            Some(2)
        );
        assert_eq!(&buffer[..2], b"ab");
        assert_eq!(
            read_available_bytes(&mut reader, &mut buffer, 8).unwrap(),
            Some(4)
        );
        assert_eq!(&buffer[..4], b"cdef");

        let mut pipe = PipeBytes::new(b"hello\n");
        assert_eq!(
            read_frame(&mut pipe, Instant::now() + Duration::from_secs(3)),
            Ok("hello".into())
        );
    }
}
