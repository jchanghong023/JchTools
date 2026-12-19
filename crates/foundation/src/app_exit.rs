//! U-09 / XB-23：每个窗口和独立后台各持有一条本地控制管道。托盘在工作线程
//! 完成预检和确认；提交前断开即撤销，提交后以实际进程退出为准。
use crate::process_identity::{process_key, user_session_key};
use std::ffi::OsString;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::windows::{
    ffi::OsStringExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_CONNECTED,
        ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SYNCHRONIZE},
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            PeekNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
        },
        Threading::{
            CreateEventW, OpenEventW, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

mod coordinator;
pub use coordinator::{check_idle_modules, coordinate, coordinate_checked, stop_idle_modules};
mod control;
pub use control::{ControlEndpoint, ControlListener};
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Prepare,
    Cancel,
    Stop,
}

static PAUSED: AtomicBool = AtomicBool::new(false);
static SERVER: Mutex<Option<File>> = Mutex::new(None);
static HOSTING_MODULES: AtomicBool = AtomicBool::new(false);
type ModuleHandler = dyn Fn(Phase) -> Reply + Send + Sync;
static MODULES: Mutex<Vec<Weak<ModuleHandler>>> = Mutex::new(Vec::new());

pub fn paused() -> bool {
    PAUSED.load(Ordering::Acquire)
}

pub fn host_modules() {
    HOSTING_MODULES.store(true, Ordering::Release);
}

pub fn hosting_modules() -> bool {
    HOSTING_MODULES.load(Ordering::Acquire)
}

/// 统一后台模块持有至工作、输出和资源回收全部结束。
pub struct ModuleLifetime {
    _handler: Option<Arc<ModuleHandler>>,
}

pub fn listen_module(
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
) -> Result<ModuleLifetime, String> {
    if !hosting_modules() {
        listen(handler)?;
        return Ok(ModuleLifetime { _handler: None });
    }
    let mut modules = MODULES.lock().map_err(|_| "后台退出登记异常")?;
    if paused() || exiting()? {
        return Err("秒启工具箱正在退出".into());
    }
    let handler: Arc<ModuleHandler> = Arc::new(handler);
    modules.retain(|registered| registered.strong_count() != 0);
    modules.push(Arc::downgrade(&handler));
    Ok(ModuleLifetime {
        _handler: Some(handler),
    })
}

fn key() -> Result<String, String> {
    let mut hash = DefaultHasher::new();
    crate::xberg_settings::application_directory()?.hash(&mut hash);
    user_session_key()?.hash(&mut hash);
    Ok(format!("jchtools-exit-{:016x}", hash.finish()))
}

fn message(error: impl std::fmt::Display) -> String {
    format!("退出通信失败：{error}")
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn gate_name() -> Result<Vec<u16>, String> {
    #[cfg(not(test))]
    let name = key()?;
    #[cfg(test)]
    let name = {
        let mut hash = DefaultHasher::new();
        std::env::var_os("JCHTOOLS_TEST_STATE_DIR").hash(&mut hash);
        format!(
            "jchtools-exit-test-{}-{:016x}",
            std::process::id(),
            hash.finish()
        )
    };
    Ok(wide(&format!(r"Local\{name}")))
}

/// 由托盘持有至截图和引擎全部结束，关闭句柄或异常退出均自动解除限制。
#[derive(Debug)]
pub struct ExitGuard {
    _event: OwnedHandle,
}

impl ExitGuard {
    fn acquire() -> Result<Self, String> {
        let name = gate_name()?;
        // SAFETY: 名称以零结尾，默认安全描述符，事件仅以存在性标识退出期。
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        let event = if raw.is_null() {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: 紧随 CreateEventW 读取当前线程错误码。
            let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            // SAFETY: 成功创建的非空句柄唯一转交给守卫。
            Ok((unsafe { OwnedHandle::from_raw_handle(raw) }, existing))
        };
        acquire_gate(event).map(|event| Self { _event: event })
    }
}

fn acquire_gate<E>(event: io::Result<(E, bool)>) -> Result<E, String> {
    let (event, existing) = event.map_err(message)?;
    if existing {
        return Err("秒启工具箱正在退出".into());
    }
    Ok(event)
}

pub fn exiting() -> Result<bool, String> {
    let name = gate_name()?;
    // SAFETY: 名称有效且以零结尾，不继承句柄。
    let raw = unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) };
    let event = if raw.is_null() {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: 独占已打开的句柄，仅探测存在性。
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    };
    gate_exists(event)
}

fn gate_exists<E>(event: io::Result<E>) -> Result<bool, String> {
    match event {
        Ok(_) => Ok(true),
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.cast_signed()) => Ok(false),
        Err(error) => Err(message(error)),
    }
}

fn available_bytes(pipe: &File) -> io::Result<usize> {
    let mut available = 0;
    // SAFETY: 管道持有有效句柄；只查询未读字节数，available 是有效的输出地址。
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &raw mut available,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(available as usize)
}

fn pipe_name(key: &str, pid: u32) -> String {
    format!(r"\\.\pipe\{key}-{pid}")
}

fn create_single_pipe(name: &[u16], inbound_size: u32) -> io::Result<File> {
    create_single_pipe_with(
        name,
        inbound_size,
        |name, access, mode, instances, outbound, inbound, timeout, security| {
            // SAFETY: 名称以零结尾，安全属性为空，其余参数均由 create_single_pipe_with 决定。
            unsafe {
                CreateNamedPipeW(
                    name, access, mode, instances, outbound, inbound, timeout, security,
                )
            }
        },
        io::Error::last_os_error,
        // SAFETY: 将成功创建的管道唯一转交给 File。
        |raw| unsafe { File::from_raw_handle(raw) },
    )
}

fn create_single_pipe_with<P>(
    name: &[u16],
    inbound_size: u32,
    create: impl FnOnce(*const u16, u32, u32, u32, u32, u32, u32, *const SECURITY_ATTRIBUTES) -> HANDLE,
    last_error: impl FnOnce() -> io::Error,
    own: impl FnOnce(HANDLE) -> P,
) -> io::Result<P> {
    let raw = create(
        name.as_ptr(),
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_REJECT_REMOTE_CLIENTS,
        1,
        8192,
        inbound_size,
        0,
        std::ptr::null(),
    );
    if raw == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    Ok(own(raw))
}

struct PipeSystem<P> {
    connect: fn(&mut P) -> bool,
    client_pid: fn(&mut P, &mut u32) -> bool,
    disconnect: fn(&mut P) -> bool,
    last_error: fn(&P) -> io::Error,
}

impl<P> PipeSystem<P> {
    fn serve(&self, pipe: &mut P, mut handle: impl FnMut(&mut P, u32)) -> io::Result<()> {
        loop {
            // 客户端可能在管道发布后、监听器开始接收前就已连接。
            if (self.connect)(pipe)
                || (self.last_error)(pipe).raw_os_error()
                    == Some(ERROR_PIPE_CONNECTED.cast_signed())
            {
                let mut pid = 0;
                if (self.client_pid)(pipe, &mut pid) {
                    handle(pipe, pid);
                } else {
                    let error = (self.last_error)(pipe);
                    tracing::warn!(%error, "未知本地管道客户端，拒绝请求");
                }
            }

            // 即使接收失败，也要复位可能已离开的客户端，才能接收下一位。
            if !(self.disconnect)(pipe) {
                let error = (self.last_error)(pipe);
                if error.raw_os_error() != Some(ERROR_PIPE_NOT_CONNECTED.cast_signed()) {
                    return Err(error);
                }
            }
        }
    }
}

const PIPE_SYSTEM: PipeSystem<File> = PipeSystem {
    connect: |pipe| {
        // SAFETY: 监听器独占有效的同步管道，不使用异步结构。
        (unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) }) != 0
    },
    client_pid: |pipe, pid| {
        // SAFETY: 管道仍由监听器持有，pid 是有效的输出地址。
        (unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), pid) }) != 0
    },
    disconnect: |pipe| {
        // SAFETY: 复位监听器独占的管道；没有连接的情况由服务循环处理。
        (unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) }) != 0
    },
    last_error: |_| io::Error::last_os_error(),
};

fn start_pipe_listener(
    mut pipe: File,
    name: &str,
    handle: impl FnMut(&mut File, u32) + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if let Err(error) = PIPE_SYSTEM.serve(&mut pipe, handle) {
                tracing::warn!(%error, "无法复位本地管道，停止监听");
            }
        })
        .map_err(message)?;
    Ok(())
}

/// 先发布管道再检查退出标记：要么进入本轮预检，要么不启动业务。
pub fn register(broker: bool) -> Result<bool, String> {
    let name = wide(&pipe_name(&key()?, std::process::id()));
    let Some(pipe) = admit_registration(|| create_single_pipe(&name, 16), exiting)? else {
        return Ok(false);
    };
    *SERVER.lock().map_err(|_| "退出通道异常")? = Some(pipe);
    if broker {
        // 代理由截图宿主最后停止，不能在前台推理结束前随窗口停止。
        start_listener(true, |_| Ok(Vec::new()))?;
    }
    Ok(true)
}

fn admit_registration<P>(
    create: impl FnOnce() -> io::Result<P>,
    exiting: impl FnOnce() -> Result<bool, String>,
) -> Result<Option<P>, String> {
    let pipe = create().map_err(message)?;
    if exiting()? {
        return Ok(None);
    }
    Ok(Some(pipe))
}

type Reply = Result<Vec<String>, String>;

pub fn listen(handler: impl Fn(Phase) -> Reply + Send + 'static) -> Result<(), String> {
    start_listener(false, handler)
}

fn start_listener(
    broker: bool,
    handler: impl Fn(Phase) -> Reply + Send + 'static,
) -> Result<(), String> {
    let Some(pipe) = SERVER.lock().map_err(|_| "退出通道异常")?.take() else {
        return Ok(());
    };
    start_pipe_listener(pipe, "app-exit", move |pipe, pid| {
        serve_exit_peer(pipe, pid, verified_process, broker, &PAUSED, &handler);
    })
}

fn serve_exit_peer<P>(
    pipe: &mut (impl Read + Write),
    pid: u32,
    verify: impl FnOnce(u32, bool) -> Result<P, String>,
    broker: bool,
    paused: &AtomicBool,
    handler: &impl Fn(Phase) -> Reply,
) {
    let Ok(_peer) = verify(pid, true) else {
        return;
    };
    if let Err(error) = respond(pipe, broker, paused, handler) {
        tracing::warn!(%error, "托盘退出通信中断");
    }
}

fn respond(
    pipe: &mut (impl Read + Write),
    broker: bool,
    paused: &AtomicBool,
    handler: &impl Fn(Phase) -> Reply,
) -> io::Result<()> {
    if broker {
        pipe.write_all(b"B\n")?;
        // 协调端收到 B 后直接关闭连接，不发送提交或取消指令。
        return match pipe.read_exact(&mut [0]) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
                ) =>
            {
                tracing::debug!("托盘退出协调端已关闭代理连接");
                Ok(())
            }
            result => result,
        };
    }
    let committed = paused.swap(true, Ordering::AcqRel);
    let result: io::Result<bool> = (|| {
        let response = match handler(Phase::Prepare) {
            Ok(labels) => {
                let mut response = String::from("P");
                for label in labels {
                    if response.len() > 1 {
                        response.push('\t');
                    }
                    response.extend(label.chars().map(|c| if c.is_control() { ' ' } else { c }));
                }
                response.push('\n');
                response
            }
            Err(error) => error_reply(&error),
        };
        let response = if response.len() > 8192 {
            "E活动任务清单过长，请先结束部分任务再退出\n"
        } else {
            &response
        };
        pipe.write_all(response.as_bytes())?;
        let mut decision = [0];
        pipe.read_exact(&mut decision)?;
        Ok(decision[0] == b'S' && response.starts_with('P'))
    })();
    if matches!(result, Ok(true)) {
        tracing::info!("收到托盘整应用退出请求");
        if let Err(error) = handler(Phase::Stop) {
            tracing::error!(%error,"停止任务失败");
            pipe.write_all(error_reply(&error).as_bytes())?;
        } else {
            pipe.write_all(b"S\n")?;
        }
    } else {
        if !committed {
            paused.store(false, Ordering::Release);
            if let Err(error) = handler(Phase::Cancel) {
                tracing::warn!(%error,"撤销退出失败");
            }
        }
        if result.is_ok() {
            pipe.write_all(b"C\n")?;
        }
    }
    result.map(|_| ())?;
    // 等对端读完再复位；DisconnectNamedPipe 会丢弃未读数据。
    let _ = pipe.read_exact(&mut [0]);
    Ok(())
}

fn error_reply(error: &str) -> String {
    format!("E{}\n", error.replace(['\r', '\n'], " "))
}

struct ProcessSystem<P> {
    open: fn(u32) -> io::Result<P>,
    image: fn(&P, &mut [u16]) -> io::Result<usize>,
    canonicalize: fn(&Path) -> io::Result<PathBuf>,
    current_exe: fn() -> io::Result<PathBuf>,
    peer_session: fn(&P) -> Result<String, String>,
    current_session: fn() -> Result<&'static str, String>,
}

impl<P> ProcessSystem<P> {
    fn expected_exe(&self, client: bool) -> Result<PathBuf, String> {
        let own = (self.current_exe)().map_err(message)?;
        let image = if client {
            "snap-ocr-worker.exe"
        } else {
            "JchTools.exe"
        };
        (self.canonicalize)(&own.with_file_name(image)).map_err(message)
    }

    fn verified_process(&self, pid: u32, client: bool) -> Result<P, String> {
        let process = (self.open)(pid).map_err(message)?;
        let mut path = vec![0u16; 32768];
        let len = (self.image)(&process, &mut path).map_err(message)?;
        let peer = OsString::from_wide(&path[..len]);
        if (self.canonicalize)(Path::new(&peer)).map_err(message)? != self.expected_exe(client)?
            || (self.peer_session)(&process)? != (self.current_session)()?
        {
            return Err("不属于当前安装或登录用户".into());
        }
        Ok(process)
    }
}

const PROCESS_SYSTEM: ProcessSystem<OwnedHandle> = ProcessSystem {
    open: |pid| {
        // SAFETY: 只申请查询与等待权限，绝不按名称终止进程。
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 成功打开且唯一持有。
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    },
    image: |process, path| {
        let mut len = path.len() as u32;
        // SAFETY: 缓冲区容量与 len 相同，查询期间持有进程句柄。
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &raw mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(len as usize)
    },
    canonicalize: Path::canonicalize,
    current_exe: std::env::current_exe,
    peer_session: |process| process_key(process.as_raw_handle()),
    current_session: user_session_key,
};

fn expected_exe(client: bool) -> Result<PathBuf, String> {
    PROCESS_SYSTEM.expected_exe(client)
}

fn verified_process(pid: u32, client: bool) -> Result<OwnedHandle, String> {
    PROCESS_SYSTEM.verified_process(pid, client)
}
