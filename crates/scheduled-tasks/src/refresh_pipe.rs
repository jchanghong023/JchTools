//! 当前 Windows 用户的固定动作通道。每条连接只代表一个等待者；关管道即解除等待。
use crate::REFRESH_LIMIT;
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::windows::{
    fs::OpenOptionsExt,
    io::{AsRawHandle, FromRawHandle},
};
use std::path::Path;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{
        LocalFree, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING,
        INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    },
    System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
        GetNamedPipeServerProcessId, PeekNamedPipe, SetNamedPipeHandleState, PIPE_NOWAIT,
        PIPE_REJECT_REMOTE_CLIENTS,
    },
};

const REQUEST: u8 = b'R';
const OK: u8 = b'1';
const FAILED: u8 = b'0';
const MAX_WAITERS: u32 = 32;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn identity<'a>(root: &Path, user: Result<&'a str, String>) -> Result<(String, &'a str), String> {
    let user = user?;
    let (sid, _) = user
        .split_once("-session-")
        .ok_or("Windows 用户会话身份无效")?;
    let mut hash = DefaultHasher::new();
    root.hash(&mut hash);
    Ok((
        format!(
            r"\\.\pipe\JchTools-ScheduledRefresh-v1-{user}-{:016x}",
            hash.finish()
        ),
        sid,
    ))
}

pub(crate) fn request(root: &Path, pid: u32, cancel: &dyn Fn() -> bool) -> bool {
    request_with::<File>(
        root,
        pid,
        cancel,
        jchtools_foundation::process_identity::user_session_key,
    )
}

pub(crate) fn request_with<T: Pipe>(
    root: &Path,
    pid: u32,
    cancel: &dyn Fn() -> bool,
    user: impl FnOnce() -> Result<&'static str, String>,
) -> bool {
    request_opening(root, pid, cancel, user, T::open)
}

fn request_opening<T: Pipe>(
    root: &Path,
    pid: u32,
    cancel: &dyn Fn() -> bool,
    user: impl FnOnce() -> Result<&'static str, String>,
    mut open: impl FnMut(&str) -> io::Result<T>,
) -> bool {
    let request_id = jchtools_foundation::logging::new_operation_id();
    let resolving = Instant::now();
    let Ok((name, _)) = identity(root, user()) else {
        tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "identity", target_pid = pid, elapsed_ms = jchtools_foundation::logging::elapsed_ms(resolving), "刷新管道身份解析失败");
        return false;
    };
    tracing::info!(event = "refresh_pipe_request_started", %request_id, attempt = 1, target = %name, target_pid = pid, "刷新管道请求开始");
    let started = Instant::now();
    let result = (|| {
        let mut attempt = 0u32;
        let mut pipe = loop {
            attempt += 1;
            if cancel() || started.elapsed() >= Duration::from_millis(250) {
                tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "connect_timeout_or_cancel", elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "刷新管道连接中止");
                return false;
            }
            match open(&name) {
                Ok(pipe) => {
                    tracing::debug!(event="refresh_pipe_connected", %request_id, attempt, target_pid=pid, "刷新管道已连接");
                    break pipe;
                }
                Err(err) if has_code(&err, ERROR_PIPE_BUSY) => {
                    tracing::debug!(event="refresh_pipe_busy", %request_id, attempt, retry_ms=20, "刷新管道忙，等待重试");
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    tracing::warn!(event = "refresh_pipe_connect_failed", %request_id, attempt, target = %name, target_pid = pid, error_kind = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "刷新管道连接失败");
                    return false;
                }
            }
        };
        let peer = pipe.peer_pid(false);
        if !matches!(peer, Ok(actual) if actual == pid) {
            let (actual_pid, error_code) = match peer {
                Ok(actual) => (actual, None),
                Err(error) => (0, error.raw_os_error()),
            };
            tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "server_identity", target_pid = pid, actual_pid, error_code, "刷新管道服务身份不匹配或查询失败");
            return false;
        }
        if let Err(error) = pipe.nowait() {
            tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "set_mode", error_code = error.raw_os_error(), "刷新管道模式设置失败");
            return false;
        }
        if cancel() {
            tracing::info!(event = "refresh_pipe_request_cancelled", %request_id, attempt = 1, stage = "before_write", "刷新管道请求已取消");
            return false;
        }
        if let Err(error) = pipe.write_all(&[REQUEST]) {
            tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "write_request", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道请求写入失败");
            return false;
        }
        tracing::debug!(event = "refresh_pipe_request_sent", %request_id, attempt = 1, target = %name, target_pid = pid, client_pid = std::process::id(), bytes = 1, "刷新管道请求已发送");
        while !cancel() && started.elapsed() < REFRESH_LIMIT {
            match read_byte(&mut pipe) {
                Ok(Some(value)) => {
                    tracing::debug!(event = "refresh_pipe_reply_received", %request_id, attempt = 1, accepted = value == OK, recognized = value == OK || value == FAILED, "刷新管道收到响应");
                    return value == OK && !cancel();
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "read_reply", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道响应读取失败");
                    return false;
                }
            }
        }
        tracing::warn!(event = "refresh_pipe_request_failed", %request_id, attempt = 1, stage = "reply_timeout_or_cancel", elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "刷新管道响应等待中止");
        false
    })();
    tracing::info!(event = "refresh_pipe_request_completed", %request_id, attempt = 1, target = %name, target_pid = pid, result, elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "刷新管道请求结束");
    result
}

fn has_code(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code.cast_signed())
}

pub(crate) trait Pipe: Read + Write + Sized {
    fn open(name: &str) -> io::Result<Self>;
    fn create(name: &[u16], descriptor: &Descriptor, first: bool) -> io::Result<Self>;
    fn peer_pid(&self, server_side: bool) -> io::Result<u32>;
    fn nowait(&self) -> io::Result<()>;
    fn connect(&self) -> io::Result<()>;
    fn available(&self) -> io::Result<u32>;
}

impl Pipe for File {
    fn open(name: &str) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            // 允许服务识别客户端，但不能模拟客户端执行其他动作。
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
    }

    fn create(name: &[u16], descriptor: &Descriptor, first: bool) -> io::Result<Self> {
        create_pipe(name, descriptor, first)
    }

    fn peer_pid(&self, server_side: bool) -> io::Result<u32> {
        let mut pid = 0;
        let handle = self.as_raw_handle().cast();
        // SAFETY: 已连接管道句柄与可写的进程 ID。
        let ok = unsafe {
            if server_side {
                GetNamedPipeClientProcessId(handle, &raw mut pid)
            } else {
                GetNamedPipeServerProcessId(handle, &raw mut pid)
            }
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(pid)
        }
    }

    fn nowait(&self) -> io::Result<()> {
        let mode = PIPE_NOWAIT;
        // SAFETY: 已连接管道句柄，mode 是可读的标量。
        if unsafe {
            SetNamedPipeHandleState(
                self.as_raw_handle().cast(),
                &raw const mode,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn connect(&self) -> io::Result<()> {
        // SAFETY: 独占服务端管道句柄，PIPE_NOWAIT 保证不阻塞调度循环。
        if unsafe { ConnectNamedPipe(self.as_raw_handle().cast(), std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn available(&self) -> io::Result<u32> {
        let mut count = 0;
        // SAFETY: 活跃管道句柄，count 可写；只查询缓冲区，不等待或消费数据。
        if unsafe {
            PeekNamedPipe(
                self.as_raw_handle().cast(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &raw mut count,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(count)
    }
}

fn read_byte(pipe: &mut impl Pipe) -> io::Result<Option<u8>> {
    let count = pipe.available()?;
    if count == 0 {
        return Ok(None);
    }
    let mut message = [0];
    if count != 1 || pipe.read(&mut message)? != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(message[0]))
}

pub(crate) struct Descriptor(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: 本结构独占 SDDL 转换成功后返回的 LocalAlloc 分配。
        unsafe { LocalFree(self.0) };
    }
}

fn create_pipe(name: &[u16], descriptor: &Descriptor, first: bool) -> io::Result<File> {
    let attrs = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .map_err(io::Error::other)?,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let flags = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    // SAFETY: UTF-16 名称及安全属性有效，句柄关闭前仅服务持有。
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            MAX_WAITERS + 1,
            16,
            16,
            0,
            &raw const attrs,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 成功创建的管道句柄所有权交给 File。
    Ok(unsafe { File::from_raw_handle(raw.cast()) })
}

#[derive(PartialEq, Eq)]
enum State {
    Request,
    Ready,
    Waiting(u64),
    Reply(bool),
    Sent,
}

struct Session<T> {
    pipe: T,
    request_id: String,
    since: Instant,
    state: State,
}

impl<T: Pipe> Session<T> {
    fn poll(&mut self) -> bool {
        if self.since.elapsed() >= REFRESH_LIMIT
            || (self.state == State::Request && self.since.elapsed() >= Duration::from_secs(1))
        {
            tracing::warn!(event = "refresh_pipe_server_failed", request_id = %self.request_id, attempt = 1, stage = "timeout", elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.since), "刷新管道会话超时");
            return false;
        }
        match read_byte(&mut self.pipe) {
            Ok(Some(REQUEST)) if self.state == State::Request => {
                tracing::debug!(event = "refresh_pipe_server_request_received", request_id = %self.request_id, attempt = 1, bytes = 1, "刷新管道收到请求");
                self.state = State::Ready;
            }
            Ok(None) => {}
            // 断开、非法动作或附加参数均不再占用等待者。
            Ok(Some(_)) => {
                tracing::warn!(event = "refresh_pipe_server_failed", request_id = %self.request_id, attempt = 1, stage = "invalid_request", "刷新管道拒绝无效请求");
                return false;
            }
            Err(error) => {
                tracing::warn!(event = "refresh_pipe_server_failed", request_id = %self.request_id, attempt = 1, stage = "read", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道读取失败");
                return false;
            }
        }
        if let State::Reply(ok) = self.state {
            match self.pipe.write(&[if ok { OK } else { FAILED }]) {
                Ok(1) => {
                    tracing::debug!(event = "refresh_pipe_server_reply_sent", request_id = %self.request_id, attempt = 1, result = ok, elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.since), "刷新管道响应已发送");
                    self.state = State::Sent;
                }
                Ok(0) => {}
                Err(error) => {
                    tracing::warn!(event = "refresh_pipe_server_failed", request_id = %self.request_id, attempt = 1, stage = "write_reply", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道响应写入失败");
                    return false;
                }
                Ok(_) => {
                    tracing::warn!(event = "refresh_pipe_server_failed", request_id = %self.request_id, attempt = 1, stage = "write_reply_length", "刷新管道响应长度异常");
                    return false;
                }
            }
        }
        true
    }
}

pub(crate) struct Server<T = File> {
    name: Vec<u16>,
    descriptor: Descriptor,
    listener: Option<T>,
    sessions: Vec<Session<T>>,
}

impl Server<File> {
    pub(crate) fn new(root: &Path) -> Result<Self, String> {
        Self::new_with(
            root,
            jchtools_foundation::process_identity::user_session_key(),
        )
    }
}

impl<T: Pipe> Server<T> {
    pub(crate) fn new_with(root: &Path, user: Result<&str, String>) -> Result<Self, String> {
        let (name, sid) = identity(root, user)?;
        tracing::debug!(event = "refresh_pipe_listener_started", target = %name, server_pid = std::process::id(), "刷新管道开始创建");
        let name = wide(&name);
        let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: 有效的零终止 SDDL 与匹配的输出指针。
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            tracing::error!(
                event = "refresh_pipe_listener_failed",
                stage = "security_descriptor",
                error_code = error.raw_os_error(),
                "刷新管道权限配置失败"
            );
            return Err("无法配置 CodeAgent 刷新管道权限".into());
        }
        let descriptor = Descriptor(descriptor);
        let listener =
            T::create(&name, &descriptor, true).map_err(|error| {
                tracing::error!(event = "refresh_pipe_listener_failed", stage = "create", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道创建失败");
                "无法创建 CodeAgent 刷新管道"
            })?;
        tracing::info!(event = "refresh_pipe_listener_ready", "刷新管道已创建");
        Ok(Self {
            name,
            descriptor,
            listener: Some(listener),
            sessions: Vec::new(),
        })
    }

    pub(crate) fn poll(&mut self) {
        self.sessions.retain_mut(Session::poll);
        for _ in 0..MAX_WAITERS {
            if self.sessions.len() >= MAX_WAITERS as usize {
                break;
            }
            let listener = self
                .listener
                .take()
                .or_else(|| match T::create(&self.name, &self.descriptor, false) {
                    Ok(pipe) => Some(pipe),
                    Err(error) => {
                        tracing::warn!(event = "refresh_pipe_listener_failed", stage = "create_next", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道后续实例创建失败");
                        None
                    }
                });
            let Some(pipe) = listener else { break };
            if let Err(error) = pipe.connect() {
                if has_code(&error, ERROR_PIPE_LISTENING) {
                    self.listener = Some(pipe);
                    break;
                }
                if !has_code(&error, ERROR_PIPE_CONNECTED) {
                    if has_code(&error, ERROR_NO_DATA) {
                        tracing::debug!(
                            event = "refresh_pipe_client_departed",
                            stage = "accept",
                            "刷新管道客户端在接收前离开"
                        );
                        // 客户端在接收之前已经离开，给下一次接收让位。
                        continue;
                    }
                    tracing::warn!(event = "refresh_pipe_listener_failed", stage = "accept", error_kind = ?error.kind(), error_code = error.raw_os_error(), "刷新管道接收失败");
                    break;
                }
            } else {
                // 非阻塞实例刚开始侦听时也可能返回成功；仅在已连接时接收请求。
                if pipe.peer_pid(true).is_err() {
                    self.listener = Some(pipe);
                    break;
                }
            }
            let peer = pipe.peer_pid(true);
            let client_pid_known = peer.is_ok();
            let client_pid = peer.unwrap_or_default();
            let mut session = Session {
                pipe,
                request_id: jchtools_foundation::logging::new_operation_id(),
                since: Instant::now(),
                state: State::Request,
            };
            tracing::debug!(event = "refresh_pipe_server_accepted", request_id = %session.request_id, attempt = 1, target = %String::from_utf16_lossy(&self.name[..self.name.len() - 1]), server_pid = std::process::id(), client_pid, client_pid_known, "刷新管道已接收客户端");
            if session.poll() {
                self.sessions.push(session);
            }
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.sessions
            .iter()
            .any(|session| session.state == State::Ready)
    }

    pub(crate) fn waiting(&self, id: u64) -> bool {
        self.sessions
            .iter()
            .any(|session| session.state == State::Waiting(id))
    }

    pub(crate) fn reject_ready(&mut self) {
        for session in &mut self.sessions {
            if session.state == State::Ready {
                session.state = State::Reply(false);
            }
        }
    }

    pub(crate) fn attach_ready(&mut self, id: u64) {
        for session in &mut self.sessions {
            if session.state == State::Ready {
                tracing::info!(event = "refresh_pipe_server_attached", request_id = %session.request_id, attempt = 1, refresh_id = id, "刷新请求已关联任务");
                session.state = State::Waiting(id);
            }
        }
    }

    pub(crate) fn finish(&mut self, id: u64, ok: bool) {
        for session in &mut self.sessions {
            if session.state == State::Waiting(id) {
                tracing::info!(event = "refresh_pipe_server_finished", request_id = %session.request_id, attempt = 1, refresh_id = id, result = ok, "刷新任务已结束");
                session.state = State::Reply(ok);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
