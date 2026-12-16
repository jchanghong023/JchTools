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

fn identity(root: &Path) -> Result<(String, &str), String> {
    let user = jchtools_foundation::process_identity::user_session_key()?;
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
    let Ok((name, _)) = identity(root) else {
        return false;
    };
    let started = Instant::now();
    let mut pipe = loop {
        if cancel() || started.elapsed() >= Duration::from_millis(250) {
            return false;
        }
        match OpenOptions::new()
            .read(true)
            .write(true)
            // 允许服务识别客户端，但不能模拟客户端执行其他动作。
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(pipe) => break pipe,
            Err(err) if has_code(&err, ERROR_PIPE_BUSY) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return false,
        }
    };
    let handle = pipe.as_raw_handle().cast();
    let mut actual_pid = 0;
    // SAFETY: handle 是已连接的管道，actual_pid 是可写 DWORD。
    if unsafe { GetNamedPipeServerProcessId(handle, &raw mut actual_pid) } == 0 || actual_pid != pid
    {
        return false;
    }
    let mode = PIPE_NOWAIT;
    // SAFETY: 已连接的管道支持切换到非阻塞等待方式。
    if unsafe {
        SetNamedPipeHandleState(handle, &raw const mode, std::ptr::null(), std::ptr::null())
    } == 0
    {
        return false;
    }
    if cancel() || pipe.write_all(&[REQUEST]).is_err() {
        return false;
    }
    while !cancel() && started.elapsed() < REFRESH_LIMIT {
        match read_byte(&mut pipe) {
            Ok(Some(value)) => return value == OK && !cancel(),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
    false
}

fn has_code(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code.cast_signed())
}

fn read_byte(pipe: &mut File) -> io::Result<Option<u8>> {
    let mut count = 0;
    // SAFETY: 活跃管道句柄，count 可写；只查询缓冲区，不等待或消费数据。
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle().cast(),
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
    if count == 0 {
        return Ok(None);
    }
    let mut message = [0];
    if count != 1 || pipe.read(&mut message)? != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(message[0]))
}

struct Descriptor(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);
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

struct Session {
    pipe: File,
    since: Instant,
    state: State,
}

impl Session {
    fn poll(&mut self) -> bool {
        if self.since.elapsed() >= REFRESH_LIMIT
            || (self.state == State::Request && self.since.elapsed() >= Duration::from_secs(1))
        {
            return false;
        }
        match read_byte(&mut self.pipe) {
            Ok(Some(REQUEST)) if self.state == State::Request => self.state = State::Ready,
            Ok(None) => {}
            // 断开、非法动作或附加参数均不再占用等待者。
            _ => return false,
        }
        if let State::Reply(ok) = self.state {
            match self.pipe.write(&[if ok { OK } else { FAILED }]) {
                Ok(1) => self.state = State::Sent,
                Ok(0) => {}
                _ => return false,
            }
        }
        true
    }
}

pub(crate) struct Server {
    name: Vec<u16>,
    descriptor: Descriptor,
    listener: Option<File>,
    sessions: Vec<Session>,
}

impl Server {
    pub(crate) fn new(root: &Path) -> Result<Self, String> {
        let (name, sid) = identity(root)?;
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
            return Err("无法配置 CodeAgent 刷新管道权限".into());
        }
        let descriptor = Descriptor(descriptor);
        let listener =
            create_pipe(&name, &descriptor, true).map_err(|_| "无法创建 CodeAgent 刷新管道")?;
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
                .or_else(|| create_pipe(&self.name, &self.descriptor, false).ok());
            let Some(pipe) = listener else { break };
            let handle = pipe.as_raw_handle().cast();
            // SAFETY: 独占服务端管道句柄，PIPE_NOWAIT 保证不阻塞调度循环。
            if unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } == 0 {
                let error = io::Error::last_os_error();
                if has_code(&error, ERROR_PIPE_LISTENING) {
                    self.listener = Some(pipe);
                    break;
                }
                if !has_code(&error, ERROR_PIPE_CONNECTED) {
                    if has_code(&error, ERROR_NO_DATA) {
                        // 客户端在接收之前已经离开，给下一次接收让位。
                        continue;
                    }
                    break;
                }
            } else {
                // 非阻塞实例刚开始侦听时也可能返回成功；仅在已连接时接收请求。
                let mut pid = 0;
                // SAFETY: handle 为服务端管道，pid 是可写 DWORD。
                if unsafe { GetNamedPipeClientProcessId(handle, &raw mut pid) } == 0 {
                    self.listener = Some(pipe);
                    break;
                }
            }
            let mut session = Session {
                pipe,
                since: Instant::now(),
                state: State::Request,
            };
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

    pub(crate) fn attach_ready(&mut self, id: u64) {
        for session in &mut self.sessions {
            if session.state == State::Ready {
                session.state = State::Waiting(id);
            }
        }
    }

    pub(crate) fn finish(&mut self, id: u64, ok: bool) {
        for session in &mut self.sessions {
            if session.state == State::Waiting(id) {
                session.state = State::Reply(ok);
            }
        }
    }
}
