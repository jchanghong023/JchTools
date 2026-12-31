//! U-09 / XB-23：每个窗口和独立后台各持有一条本地控制管道。托盘在工作线程
//! 完成预检和确认；提交前断开即撤销，提交后以实际进程退出为准。
use crate::process_identity::{process_key, user_session_key};
use std::ffi::{c_void, OsString};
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
        ERROR_PIPE_LISTENING, ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SYNCHRONIZE},
    System::{
        IO::OVERLAPPED,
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
 pub use coordinator::{coordinate, coordinate_checked, coordinate_progress, stopping};
pub mod maintenance;
mod control;
pub use control::{ControlEndpoint, ControlListener, ControlRequestError, ScopedControlListener};
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Prepare,
    Cancel,
    Stop,
}

static PAUSED: ExitPause = ExitPause::new(false);

struct ExitPause {
    active: AtomicBool,
    timing: Mutex<PauseTiming>,
}

#[derive(Clone, Copy)]
enum PauseTiming {
    Idle,
    Preparing(i64),
    Cancelled(i64, i64),
}

fn wall_time_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

impl ExitPause {
    const fn new(active: bool) -> Self {
        Self {
            active: AtomicBool::new(active),
            timing: Mutex::new(PauseTiming::Idle),
        }
    }

    fn load(&self, ordering: Ordering) -> bool {
        self.active.load(ordering)
    }

    fn begin(&self, at: i64) -> bool {
        let mut timing = self.timing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let already_paused = self.active.swap(true, Ordering::AcqRel);
        if !already_paused {
            *timing = PauseTiming::Preparing(at);
        }
        already_paused
    }

    fn cancel(&self, at: i64) {
        let mut timing = self.timing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *timing = match *timing {
            PauseTiming::Preparing(start) if start <= at => PauseTiming::Cancelled(start, at),
            _ => PauseTiming::Idle,
        };
        self.active.store(false, Ordering::Release);
    }

    fn cancelled(&self) -> Option<(i64, i64)> {
        match *self.timing.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
            PauseTiming::Cancelled(start, end) => Some((start, end)),
            _ => None,
        }
    }
}

/// 本进程最近一次已撤销的预检起止时刻（Unix 毫秒）；新预检开始时失效。
pub fn cancelled_pause() -> Option<(i64, i64)> {
    PAUSED.cancelled()
}
static SERVER: Mutex<Option<File>> = Mutex::new(None);
static HOSTING_MODULES: AtomicBool = AtomicBool::new(false);
type ModuleHandler = dyn Fn(Phase) -> Reply + Send + Sync;
type ModuleSeal = dyn Fn() -> Reply + Send + Sync;

struct Module {
    name: &'static str,
    handler: Box<ModuleHandler>,
    seal: Option<Box<ModuleSeal>>,
    stop_in_progress: Mutex<()>,
}

impl Module {
    fn phase(&self, phase: Phase) -> Reply {
        if phase == Phase::Stop {
            // A timed-out coordinator may be retried while the original stop is still running.
            let _stop = match self.stop_in_progress.try_lock() {
                Ok(stop) => stop,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(Vec::new()),
                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            };
            (self.handler)(phase)
        } else {
            (self.handler)(phase)
        }
    }

    fn seal(&self) -> Reply {
        self.seal.as_ref().map_or_else(|| self.phase(Phase::Prepare), |seal| seal())
    }
}

static MODULES: Mutex<Vec<Weak<Module>>> = Mutex::new(Vec::new());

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
    _handler: Option<Arc<Module>>,
}

pub fn listen_module(
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
) -> Result<ModuleLifetime, String> {
    listen_named_module("后台模块", handler)
}

pub fn listen_named_module(
    name: &'static str,
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
) -> Result<ModuleLifetime, String> {
    if !hosting_modules() {
        listen(handler)?;
        return Ok(ModuleLifetime { _handler: None });
    }
    register_module(name, handler, None)
}

pub fn listen_sealed_module(
    name: &'static str,
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
    seal: impl Fn() -> Reply + Send + Sync + 'static,
) -> Result<ModuleLifetime, String> {
    register_module(name, handler, Some(Box::new(seal)))
}

fn register_module(
    name: &'static str,
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
    seal: Option<Box<ModuleSeal>>,
) -> Result<ModuleLifetime, String> {
    let mut modules = MODULES.lock().map_err(|_| "后台退出登记异常")?;
    if paused() || exiting()? {
        return Err("秒启工具箱正在退出".into());
    }
    let handler = Arc::new(Module {
        name,
        handler: Box::new(once_committed(handler)),
        seal,
        stop_in_progress: Mutex::new(()),
    });
    modules.retain(|registered| registered.strong_count() != 0);
    modules.push(Arc::downgrade(&handler));
    Ok(ModuleLifetime {
        _handler: Some(handler),
    })
}

fn once_committed(
    handler: impl Fn(Phase) -> Reply + Send + Sync + 'static,
) -> impl Fn(Phase) -> Reply + Send + Sync + 'static {
    // The coordinator serializes local phases. A failed stop can be retried, but an already
    // committed module may only be observed while its remaining work reaches a terminal state.
    let committed = AtomicBool::new(false);
    move |phase| {
        if committed.load(Ordering::Acquire) && matches!(phase, Phase::Cancel | Phase::Stop) {
            return Ok(Vec::new());
        }
        let result = handler(phase);
        if phase == Phase::Stop && result.is_ok() {
            committed.store(true, Ordering::Release);
        }
        result
    }
}

fn key() -> Result<String, String> {
    key_at(&crate::app_paths::application_directory()?)
}

fn key_at(directory: &Path) -> Result<String, String> {
    key_at_with(directory, user_session_key)
}

fn key_at_with(
    directory: &Path,
    session: impl FnOnce() -> Result<&'static str, String>,
) -> Result<String, String> {
    let mut hash = DefaultHasher::new();
    directory.hash(&mut hash);
    session()?.hash(&mut hash);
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
    let name = {
        let directory = crate::app_paths::application_directory()?;
        key_at(maintenance::gate_root(&directory)?)?
    };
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
        Self::acquire_named(&gate_name()?)
    }

    fn acquire_named(name: &[u16]) -> Result<Self, String> {
        // SAFETY: 名称以零结尾，默认安全描述符，事件仅以存在性标识退出期。
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        acquire_gate(event_from_raw(raw, io::Error::last_os_error))
            .map(|event| Self { _event: event })
    }

    fn retain_named(name: &[u16]) -> Result<Self, String> {
        // SAFETY: The terminated name remains valid for the duration of this call.
        let event = unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(message(io::Error::last_os_error()));
        }
        // SAFETY: The successful call returned a new uniquely owned handle.
        Ok(Self { _event: unsafe { OwnedHandle::from_raw_handle(event) } })
    }
}

fn event_from_raw(
    raw: HANDLE,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<(OwnedHandle, bool)> {
    if raw.is_null() {
        return Err(last_error());
    }
    // SAFETY: 紧随 CreateEventW 读取当前线程错误码。
    let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: 成功创建的非空句柄唯一转交给守卫。
    Ok((unsafe { OwnedHandle::from_raw_handle(raw) }, existing))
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

struct PipeApi {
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
    disconnect: unsafe extern "system" fn(HANDLE) -> i32,
    peek: unsafe extern "system" fn(HANDLE, *mut c_void, u32, *mut u32, *mut u32, *mut u32) -> i32,
    last_error: fn() -> io::Error,
}

const PIPE_API: PipeApi = PipeApi {
    create: CreateNamedPipeW,
    connect: ConnectNamedPipe,
    client_pid: GetNamedPipeClientProcessId,
    disconnect: DisconnectNamedPipe,
    peek: PeekNamedPipe,
    last_error: io::Error::last_os_error,
};

fn available_bytes(pipe: &File) -> io::Result<usize> {
    available_bytes_with(&PIPE_API, pipe.as_raw_handle())
}

fn available_bytes_with(api: &PipeApi, handle: HANDLE) -> io::Result<usize> {
    let mut available = 0;
    // SAFETY: 管道持有有效句柄；只查询未读字节数，available 是有效的输出地址。
    if unsafe {
        (api.peek)(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &raw mut available,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err((api.last_error)());
    }
    Ok(available as usize)
}

fn connect_pipe(api: &PipeApi, handle: HANDLE) -> bool {
    // SAFETY: 监听器独占有效的同步管道，不使用异步结构。
    unsafe { (api.connect)(handle, std::ptr::null_mut()) != 0 }
}

fn client_pipe_pid(api: &PipeApi, handle: HANDLE, pid: &mut u32) -> bool {
    // SAFETY: 管道仍由监听器持有，pid 是有效的输出地址。
    unsafe { (api.client_pid)(handle, &raw mut *pid) != 0 }
}

fn disconnect_pipe(api: &PipeApi, handle: HANDLE) -> bool {
    // SAFETY: 复位监听器独占的管道；没有连接的情况由服务循环处理。
    unsafe { (api.disconnect)(handle) != 0 }
}

fn pipe_name(key: &str, pid: u32) -> String {
    format!(r"\\.\pipe\{key}-{pid}")
}

fn create_single_pipe(name: &[u16], inbound_size: u32) -> io::Result<File> {
    create_pipe_with_api(name, inbound_size, &PIPE_API, |raw| {
        // SAFETY: 将成功创建的管道唯一转交给 File。
        unsafe { File::from_raw_handle(raw) }
    })
}

fn create_pipe_with_api<P>(
    name: &[u16],
    inbound_size: u32,
    api: &PipeApi,
    own: impl FnOnce(HANDLE) -> P,
) -> io::Result<P> {
    create_single_pipe_with(
        name,
        inbound_size,
        |name, access, mode, instances, outbound, inbound, timeout, security| {
            // SAFETY: 名称以零结尾，安全属性为空，其余参数均由 create_single_pipe_with 决定。
            unsafe {
                (api.create)(
                    name, access, mode, instances, outbound, inbound, timeout, security,
                )
            }
        },
        || (api.last_error)(),
        own,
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
    fn serve(&self, pipe: &mut P, handle: impl FnMut(&mut P, u32)) -> io::Result<()> {
        self.serve_until(pipe, handle, || false, || {})
    }

    fn serve_until(
        &self,
        pipe: &mut P,
        mut handle: impl FnMut(&mut P, u32),
        stopped: impl Fn() -> bool,
        wait: impl Fn(),
    ) -> io::Result<()> {
        while !stopped() {
            // 客户端可能在管道发布后、监听器开始接收前就已连接。
            let connected = if (self.connect)(pipe) {
                true
            } else {
                match (self.last_error)(pipe).raw_os_error() {
                    Some(code) if code == ERROR_PIPE_LISTENING.cast_signed() => {
                        wait();
                        continue;
                    }
                    Some(code) if code == ERROR_PIPE_CONNECTED.cast_signed() => true,
                    _ => false,
                }
            };
            if connected && !stopped() {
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
        Ok(())
    }
}

const PIPE_SYSTEM: PipeSystem<File> = PipeSystem {
    connect: |pipe| connect_pipe(&PIPE_API, pipe.as_raw_handle()),
    client_pid: |pipe, pid| client_pipe_pid(&PIPE_API, pipe.as_raw_handle(), pid),
    disconnect: |pipe| disconnect_pipe(&PIPE_API, pipe.as_raw_handle()),
    last_error: |_| (PIPE_API.last_error)(),
};

fn start_pipe_listener<H: FnMut(&mut File, u32)>(
    pipe: File,
    name: &str,
    initialize: impl FnOnce() -> H + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || run_pipe_listener(pipe, PIPE_SYSTEM, initialize))
        .map_err(message)?;
    Ok(())
}

fn run_scoped_pipe_listener(
    mut pipe: File,
    stopped: &AtomicBool,
    handle: impl FnMut(&mut File, u32),
) {
    if let Err(error) = PIPE_SYSTEM.serve_until(
        &mut pipe,
        handle,
        || stopped.load(Ordering::Acquire),
        || std::thread::park_timeout(std::time::Duration::from_millis(10)),
    ) {
        tracing::warn!(%error, "无法复位前台控制管道，停止监听");
    }
}

fn run_pipe_listener<P, H: FnMut(&mut P, u32)>(
    mut pipe: P,
    system: PipeSystem<P>,
    initialize: impl FnOnce() -> H,
) {
    if let Err(error) = system.serve(&mut pipe, initialize()) {
        tracing::warn!(%error, "无法复位本地管道，停止监听");
    }
}

/// 先发布管道再检查退出标记：要么进入本轮预检，要么不启动业务。
pub fn register(broker: bool) -> Result<bool, String> {
    let name = wide(&pipe_name(&key()?, std::process::id()));
    register_with(
        name,
        broker,
        create_single_pipe,
        exiting,
        |pipe| {
            *SERVER.lock().map_err(|_| "退出通道异常")? = Some(pipe);
            Ok(())
        },
        // 代理由截图宿主最后停止，不能在前台推理结束前随窗口停止。
        || start_listener(true, |_| Ok(Vec::new())),
    )
}

fn register_with<P>(
    name: Vec<u16>,
    broker: bool,
    create: impl FnOnce(&[u16], u32) -> io::Result<P>,
    exiting: impl FnOnce() -> Result<bool, String>,
    publish: impl FnOnce(P) -> Result<(), String>,
    start_broker: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let Some(pipe) = admit_registration(|| create(&name, 16), exiting)? else {
        return Ok(false);
    };
    publish(pipe)?;
    if broker {
        start_broker()?;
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
    start_pipe_listener(pipe, "app-exit", move || move |pipe: &mut File, pid| {
        serve_exit_peer_with(
            pipe,
            pid,
            broker,
            &PAUSED,
            &handler,
            verified_process,
            |pid| maintenance::helper_process(pid).or_else(|error| {
                if broker { Err(error) } else { maintenance::installer_foreground_helper(pid) }
            }),
        );
    })
}

#[allow(clippy::too_many_arguments)]
fn serve_exit_peer_with<P, Q>(
    pipe: &mut Q,
    pid: u32,
    broker: bool,
    paused: &ExitPause,
    handler: &impl Fn(Phase) -> Reply,
    verify: impl Fn(u32, bool) -> Result<P, String>,
    helper: impl FnOnce(u32) -> Result<P, String>,
) where
    Q: Read + Write,
{
    serve_exit_peer(
        pipe,
        pid,
        |pid, client| {
            verify(pid, client)
                .or_else(|_| verify(pid, false))
                .or_else(|_| helper(pid))
        },
        broker,
        paused,
        handler,
    );
}

fn serve_exit_peer<P>(
    pipe: &mut (impl Read + Write),
    pid: u32,
    verify: impl FnOnce(u32, bool) -> Result<P, String>,
    broker: bool,
    paused: &ExitPause,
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
    paused: &ExitPause,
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
    let committed = paused.begin(wall_time_ms());
    let result: io::Result<bool> = (|| {
        loop {
            let response = prepare_reply(handler(Phase::Prepare));
            pipe.write_all(response.as_bytes())?;
            let mut decision = [0];
            pipe.read_exact(&mut decision)?;
            match decision[0] {
                b'R' => continue,
                b'S' if response.starts_with('P') => return Ok(true),
                _ => return Ok(false),
            }
        }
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
            paused.cancel(wall_time_ms());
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

fn prepare_reply(result: Reply) -> String {
    match result {
        Ok(labels) => {
            let mut response = String::from("P");
            for label in labels {
                if response.len() > 1 { response.push('\t'); }
                response.extend(label.chars().map(|c| if c.is_control() { ' ' } else { c }));
            }
            response.push('\n');
            if response.len() > 8192 { return "E活动任务清单过长，请先结束部分任务再退出\n".into(); }
            response
        }
        Err(error) => error_reply(&error),
    }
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
            crate::app_identity::BACKGROUND_EXE
        } else {
            crate::app_identity::DESKTOP_EXE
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

struct ProcessApi {
    open: unsafe extern "system" fn(u32, i32, u32) -> HANDLE,
    image: unsafe extern "system" fn(HANDLE, u32, *mut u16, *mut u32) -> i32,
    last_error: fn() -> io::Error,
}

const PROCESS_API: ProcessApi = ProcessApi {
    open: OpenProcess,
    image: QueryFullProcessImageNameW,
    last_error: io::Error::last_os_error,
};

fn open_process_with<P>(
    api: &ProcessApi,
    pid: u32,
    access: u32,
    own: impl FnOnce(HANDLE) -> P,
) -> io::Result<P> {
    // SAFETY: 只申请查询与等待权限，绝不按名称终止进程。
    let raw = unsafe { (api.open)(access, 0, pid) };
    if raw.is_null() {
        return Err((api.last_error)());
    }
    Ok(own(raw))
}

fn query_process_image(api: &ProcessApi, raw: HANDLE, path: &mut [u16]) -> io::Result<usize> {
    let mut len = path.len() as u32;
    // SAFETY: 缓冲区容量与 len 相同，调用方保证句柄在查询期间有效。
    if unsafe { (api.image)(raw, 0, path.as_mut_ptr(), &raw mut len) } == 0 {
        return Err((api.last_error)());
    }
    Ok(len as usize)
}

const PROCESS_SYSTEM: ProcessSystem<OwnedHandle> = ProcessSystem {
    open: |pid| {
        open_process_with(
            &PROCESS_API,
            pid,
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            |raw| {
                // SAFETY: 成功打开且唯一持有。
                unsafe { OwnedHandle::from_raw_handle(raw) }
            },
        )
    },
    image: |process, path| query_process_image(&PROCESS_API, process.as_raw_handle(), path),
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

#[cfg(test)]
mod direct_tests {
    #![allow(clippy::unwrap_used)]

    use super::tests::PipeBytes;
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Handle = windows_sys::Win32::Foundation::HANDLE;
    type SecurityAttributes = windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    type Overlapped = windows_sys::Win32::System::IO::OVERLAPPED;

    static CREATE_ARGS_MATCH: AtomicBool = AtomicBool::new(false);
    static OPEN_ARGS_MATCH: AtomicBool = AtomicBool::new(false);
    static IMAGE_ARGS_MATCH: AtomicBool = AtomicBool::new(false);

    fn fake_error() -> io::Error {
        io::Error::from_raw_os_error(5)
    }

    unsafe extern "system" fn fake_create_ok(
        name: *const u16,
        access: u32,
        mode: u32,
        instances: u32,
        outbound: u32,
        inbound: u32,
        timeout: u32,
        security: *const SecurityAttributes,
    ) -> Handle {
        let matched = !name.is_null()
            && access
                == (windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX
                    | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_FIRST_PIPE_INSTANCE)
            && mode == windows_sys::Win32::System::Pipes::PIPE_REJECT_REMOTE_CLIENTS
            && instances == 1
            && outbound == 8192
            && inbound == 16
            && timeout == 0
            && security.is_null();
        CREATE_ARGS_MATCH.store(matched, Ordering::Release);
        std::ptr::dangling_mut()
    }

    unsafe extern "system" fn fake_create_fail(
        _name: *const u16,
        _access: u32,
        _mode: u32,
        _instances: u32,
        _outbound: u32,
        _inbound: u32,
        _timeout: u32,
        _security: *const SecurityAttributes,
    ) -> Handle {
        windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
    }

    unsafe extern "system" fn fake_connect_ok(_handle: Handle, _overlapped: *mut Overlapped) -> i32 {
        1
    }

    unsafe extern "system" fn fake_connect_fail(
        _handle: Handle,
        _overlapped: *mut Overlapped,
    ) -> i32 {
        0
    }

    unsafe extern "system" fn fake_client_pid_ok(handle: Handle, pid: *mut u32) -> i32 {
        if handle.is_null() || pid.is_null() {
            return 0;
        }
        // SAFETY: 测试 stub 核实指针非空后写入 PID。
        unsafe { pid.write(4321) };
        1
    }

    unsafe extern "system" fn fake_client_pid_fail(_handle: Handle, _pid: *mut u32) -> i32 {
        0
    }

    unsafe extern "system" fn fake_disconnect_ok(_handle: Handle) -> i32 {
        1
    }

    unsafe extern "system" fn fake_disconnect_fail(_handle: Handle) -> i32 {
        0
    }

    unsafe extern "system" fn fake_peek_ok(
        _handle: Handle,
        _buffer: *mut c_void,
        _size: u32,
        _read: *mut u32,
        available: *mut u32,
        _left: *mut u32,
    ) -> i32 {
        if available.is_null() {
            return 0;
        }
        // SAFETY: 测试 stub 核实输出指针非空后写入可读字节数。
        unsafe { available.write(23) };
        1
    }

    unsafe extern "system" fn fake_peek_fail(
        _handle: Handle,
        _buffer: *mut c_void,
        _size: u32,
        _read: *mut u32,
        _available: *mut u32,
        _left: *mut u32,
    ) -> i32 {
        0
    }

    const FAKE_PIPE_API: PipeApi = PipeApi {
        create: fake_create_ok,
        connect: fake_connect_ok,
        client_pid: fake_client_pid_ok,
        disconnect: fake_disconnect_ok,
        peek: fake_peek_ok,
        last_error: fake_error,
    };

    const FAIL_PIPE_API: PipeApi = PipeApi {
        create: fake_create_fail,
        connect: fake_connect_fail,
        client_pid: fake_client_pid_fail,
        disconnect: fake_disconnect_fail,
        peek: fake_peek_fail,
        last_error: fake_error,
    };

    unsafe extern "system" fn fake_open_ok(access: u32, inherit: i32, pid: u32) -> Handle {
        let matched = access
            == (windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION
                | windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE)
            && inherit == 0
            && pid == 77;
        OPEN_ARGS_MATCH.store(matched, Ordering::Release);
        std::ptr::dangling_mut()
    }

    unsafe extern "system" fn fake_open_fail(_access: u32, _inherit: i32, _pid: u32) -> Handle {
        std::ptr::null_mut()
    }

    unsafe extern "system" fn fake_image_ok(
        raw: Handle,
        flags: u32,
        path: *mut u16,
        len: *mut u32,
    ) -> i32 {
        if raw.is_null() || path.is_null() || len.is_null() {
            return 0;
        }
        // SAFETY: 测试 stub 已核对指针非空，lpdwsize 指向有效 u32。
        let capacity = unsafe { len.read() };
        // SAFETY: 测试 stub 已核对 path 非空且测试缓冲至少可写三个 u16。
        unsafe {
            path.write(0x4a);
        }
        // SAFETY: 同上，偏移一位仍在测试缓冲范围内。
        unsafe {
            path.add(1).write(0x54);
        }
        // SAFETY: 同上，偏移两位仍在测试缓冲范围内。
        unsafe {
            path.add(2).write(0x53);
        }
        // SAFETY: 测试 stub 已核对 len 非空。
        unsafe {
            len.write(3);
        }
        let matched =
            raw == std::ptr::dangling_mut::<c_void>() && flags == 0 && capacity == 16;
        IMAGE_ARGS_MATCH.store(matched, Ordering::Release);
        1
    }

    unsafe extern "system" fn fake_image_fail(
        _raw: Handle,
        _flags: u32,
        _path: *mut u16,
        _len: *mut u32,
    ) -> i32 {
        0
    }

    const FAKE_PROCESS_API: ProcessApi = ProcessApi {
        open: fake_open_ok,
        image: fake_image_ok,
        last_error: fake_error,
    };

    const FAIL_PROCESS_API: ProcessApi = ProcessApi {
        open: fake_open_fail,
        image: fake_image_fail,
        last_error: fake_error,
    };

    #[test]
    fn exit_key_is_stable_per_directory_and_session_and_propagates_session_failure() {
        let directory = Path::new("C:/install/one");
        let first = key_at_with(directory, || Ok("user-1:session-3")).unwrap();
        let repeat = key_at_with(directory, || Ok("user-1:session-3")).unwrap();
        assert_eq!(first, repeat);
        let suffix = first.strip_prefix("jchtools-exit-").unwrap();
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(
            first,
            key_at_with(Path::new("C:/install/two"), || Ok("user-1:session-3")).unwrap()
        );
        assert_ne!(
            first,
            key_at_with(directory, || Ok("user-1:session-4")).unwrap()
        );
        let sessions = Cell::new(0);
        let error = key_at_with(directory, || {
            sessions.set(sessions.get() + 1);
            Err("session unavailable".into())
        })
        .unwrap_err();
        assert_eq!(error, "session unavailable");
        assert_eq!(sessions.get(), 1);
    }

    #[test]
    fn uncreated_event_handle_reports_the_native_error_without_owning_a_handle() {
        let error = event_from_raw(std::ptr::null_mut(), || io::Error::from_raw_os_error(5))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
    }

    #[test]
    fn pipe_boundaries_map_native_results_and_preserve_arguments() {
        CREATE_ARGS_MATCH.store(false, Ordering::Release);
        let name = wide("test-pipe");
        let owned = create_pipe_with_api(&name, 16, &FAKE_PIPE_API, |raw| raw).unwrap();
        assert_eq!(owned, std::ptr::dangling_mut::<c_void>());
        assert!(CREATE_ARGS_MATCH.load(Ordering::Acquire));
        let error = create_pipe_with_api::<()>(&name, 16, &FAIL_PIPE_API, |_| {
            panic!("失败不得接管句柄")
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));

        assert_eq!(
            available_bytes_with(&FAKE_PIPE_API, std::ptr::dangling_mut()).unwrap(),
            23
        );
        let error = available_bytes_with(&FAIL_PIPE_API, std::ptr::dangling_mut()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));

        assert!(connect_pipe(&FAKE_PIPE_API, std::ptr::dangling_mut()));
        assert!(!connect_pipe(&FAIL_PIPE_API, std::ptr::dangling_mut()));
        let mut pid = 0;
        assert!(client_pipe_pid(
            &FAKE_PIPE_API,
            std::ptr::dangling_mut(),
            &mut pid
        ));
        assert_eq!(pid, 4321);
        let mut untouched = 9;
        assert!(!client_pipe_pid(
            &FAIL_PIPE_API,
            std::ptr::dangling_mut(),
            &mut untouched
        ));
        assert_eq!(untouched, 9);
        assert!(disconnect_pipe(&FAKE_PIPE_API, std::ptr::dangling_mut()));
        assert!(!disconnect_pipe(&FAIL_PIPE_API, std::ptr::dangling_mut()));
    }

    #[test]
    fn listener_dispatches_a_verified_peer_and_stops_on_reset_failure() {
        struct ListenerState {
            step: Rc<Cell<u8>>,
        }
        let step = Rc::new(Cell::new(0));
        let system = PipeSystem::<ListenerState> {
            connect: |_| false,
            client_pid: |state, pid| {
                assert_eq!(state.step.get(), 1);
                *pid = 43;
                true
            },
            disconnect: |state| {
                state.step.set(2);
                false
            },
            last_error: |state| {
                let code = match state.step.get() {
                    1 => windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED,
                    _ => windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED,
                };
                io::Error::from_raw_os_error(code.cast_signed())
            },
        };
        let handled = Rc::new(Cell::new(None));
        let seen = Rc::clone(&handled);
        let initializing = Rc::clone(&step);
        run_pipe_listener(
            ListenerState {
                step: Rc::clone(&step),
            },
            system,
            move || {
                initializing.set(1);
                move |state: &mut ListenerState, pid| {
                    assert_eq!(state.step.get(), 1);
                    assert_eq!(pid, 43);
                    seen.set(Some(pid));
                }
            },
        );
        assert_eq!(handled.get(), Some(43));
        assert_eq!(step.get(), 2);
    }

    #[test]
    fn registration_publishes_only_after_exit_check_and_starts_broker_last() {
        let expected_name = wide(r"\\.\pipe\test-register");
        let log = Rc::new(RefCell::new(Vec::new()));
        let name = expected_name.clone();
        let result = register_with(
            expected_name.clone(),
            false,
            |actual, inbound| {
                assert_eq!(actual, name.as_slice());
                assert_eq!(inbound, 16);
                log.borrow_mut().push("create");
                Ok("pipe")
            },
            || {
                log.borrow_mut().push("exiting");
                Ok(false)
            },
            |pipe| {
                assert_eq!(pipe, "pipe");
                log.borrow_mut().push("publish");
                Ok(())
            },
            || panic!("非代理不得启动监听"),
        );
        assert_eq!(result, Ok(true));
        assert_eq!(
            log.borrow().as_slice(),
            &["create", "exiting", "publish"][..]
        );

        log.borrow_mut().clear();
        let result = register_with(
            expected_name.clone(),
            false,
            |_, _| {
                log.borrow_mut().push("create");
                Ok("pipe")
            },
            || {
                log.borrow_mut().push("exiting");
                Ok(true)
            },
            |_| panic!("退出中不得发布管道"),
            || panic!("退出中不得启动监听"),
        );
        assert_eq!(result, Ok(false));
        assert_eq!(log.borrow().as_slice(), &["create", "exiting"][..]);

        log.borrow_mut().clear();
        let error = register_with::<&str>(
            expected_name.clone(),
            false,
            |_, _| {
                log.borrow_mut().push("create");
                Err(io::Error::other("create failed"))
            },
            || panic!("创建失败后不得检查退出标记"),
            |_| panic!("创建失败后不得发布"),
            || panic!("创建失败后不得启动监听"),
        )
        .unwrap_err();
        assert_eq!(error, message("create failed"));
        assert_eq!(log.borrow().as_slice(), &["create"][..]);

        log.borrow_mut().clear();
        let error = register_with(
            expected_name.clone(),
            true,
            |_, _| Ok("pipe"),
            || Ok(false),
            |_| {
                log.borrow_mut().push("publish");
                Err("publish failed".into())
            },
            || panic!("发布失败后不得启动监听"),
        )
        .unwrap_err();
        assert_eq!(error, "publish failed");
        assert_eq!(log.borrow().as_slice(), &["publish"][..]);

        log.borrow_mut().clear();
        let error = register_with(
            expected_name.clone(),
            true,
            |_, _| Ok("pipe"),
            || Ok(false),
            |_| {
                log.borrow_mut().push("publish");
                Ok(())
            },
            || {
                log.borrow_mut().push("broker");
                Err("broker failed".into())
            },
        )
        .unwrap_err();
        assert_eq!(error, "broker failed");
        assert_eq!(log.borrow().as_slice(), &["publish", "broker"][..]);

        let result = register_with(
            expected_name,
            true,
            |_, _| Ok("pipe"),
            || Ok(false),
            |_| Ok(()),
            || Ok(()),
        );
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn exit_peer_fallback_distinguishes_worker_desktop_and_maintenance_roles() {
        let paused = ExitPause::new(false);
        let broker = |_: Phase| -> Reply { panic!("代理不能调用业务") };

        let roles = RefCell::new(Vec::new());
        let helper = Cell::new(false);
        let mut pipe = PipeBytes::new(b"");
        serve_exit_peer_with(
            &mut pipe,
            43,
            true,
            &paused,
            &broker,
            |pid, client| {
                roles.borrow_mut().push((pid, client));
                Ok(())
            },
            |_| {
                helper.set(true);
                Err("helper must not run".into())
            },
        );
        assert_eq!(roles.borrow().as_slice(), &[(43_u32, true)][..]);
        assert!(!helper.get());
        assert_eq!(pipe.outbound, b"B\n");

        let roles = RefCell::new(Vec::new());
        let helper = Cell::new(false);
        let mut pipe = PipeBytes::new(b"");
        serve_exit_peer_with(
            &mut pipe,
            43,
            true,
            &paused,
            &broker,
            |pid, client| {
                roles.borrow_mut().push((pid, client));
                if client {
                    Err("后台角色不匹配".into())
                } else {
                    Ok(())
                }
            },
            |_| {
                helper.set(true);
                Err("helper must not run".into())
            },
        );
        assert_eq!(
            roles.borrow().as_slice(),
            &[(43_u32, true), (43_u32, false)][..]
        );
        assert!(!helper.get());
        assert_eq!(pipe.outbound, b"B\n");

        let helper_pid = Cell::new(None::<u32>);
        let mut pipe = PipeBytes::new(b"");
        serve_exit_peer_with(
            &mut pipe,
            43,
            true,
            &paused,
            &broker,
            |_, _| Err("不属于当前安装或登录用户".into()),
            |pid| {
                helper_pid.set(Some(pid));
                Ok(())
            },
        );
        assert_eq!(helper_pid.get(), Some(43));
        assert_eq!(pipe.outbound, b"B\n");

        let mut pipe = PipeBytes::new(b"");
        serve_exit_peer_with(
            &mut pipe,
            43,
            true,
            &paused,
            &broker,
            |_, _| -> Result<(), String> { Err("不属于当前安装或登录用户".into()) },
            |_| Err("不是维护程序".into()),
        );
        assert!(pipe.outbound.is_empty());
    }

    #[test]
    fn repeated_preflight_request_loops_until_commit_or_cancel() {
        let paused = ExitPause::new(false);
        let mut pipe = PipeBytes::new(b"RS");
        let prepares = Cell::new(0);
        respond(&mut pipe, false, &paused, &|phase| match phase {
            Phase::Prepare => {
                prepares.set(prepares.get() + 1);
                Ok(vec![format!("任务{}", prepares.get())])
            }
            Phase::Stop => Ok(Vec::new()),
            Phase::Cancel => panic!("提交后不得取消"),
        })
        .unwrap();
        assert_eq!(prepares.get(), 2);
        assert_eq!(pipe.outbound, "P任务1\nP任务2\nS\n".as_bytes());
        assert!(paused.load(Ordering::Acquire));

        let paused = ExitPause::new(false);
        let mut pipe = PipeBytes::new(b"R?");
        let prepares = Cell::new(0);
        let cancelled = Cell::new(false);
        respond(&mut pipe, false, &paused, &|phase| match phase {
            Phase::Prepare => {
                prepares.set(prepares.get() + 1);
                Ok(vec!["任务".into()])
            }
            Phase::Cancel => {
                cancelled.set(true);
                Ok(Vec::new())
            }
            Phase::Stop => panic!("取消后不得停止"),
        })
        .unwrap();
        assert_eq!(prepares.get(), 2);
        assert!(cancelled.get());
        assert_eq!(pipe.outbound, "P任务\nP任务\nC\n".as_bytes());
        assert!(!paused.load(Ordering::Acquire));
    }

    #[test]
    fn process_boundaries_map_native_handles_and_image_errors() {
        OPEN_ARGS_MATCH.store(false, Ordering::Release);
        let raw = open_process_with(
            &FAKE_PROCESS_API,
            77,
            windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION
                | windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE,
            |raw| raw,
        )
        .unwrap();
        assert_eq!(raw, std::ptr::dangling_mut::<c_void>());
        assert!(OPEN_ARGS_MATCH.load(Ordering::Acquire));
        let error = open_process_with::<()>(&FAIL_PROCESS_API, 77, 0, |_| {
            panic!("失败不得接管进程句柄")
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));

        IMAGE_ARGS_MATCH.store(false, Ordering::Release);
        let mut path = vec![0_u16; 16];
        assert_eq!(
            query_process_image(&FAKE_PROCESS_API, raw, &mut path).unwrap(),
            3
        );
        assert_eq!(path[..3].to_vec(), [0x4a_u16, 0x54, 0x53]);
        assert!(IMAGE_ARGS_MATCH.load(Ordering::Acquire));
        let error = query_process_image(&FAIL_PROCESS_API, raw, &mut path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
    }
}
