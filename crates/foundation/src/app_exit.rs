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
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_CONNECTED,
        INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SYNCHRONIZE},
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            PIPE_REJECT_REMOTE_CLIENTS,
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
    if cfg!(any(test, feature = "test-hooks")) {
        std::env::var_os("JCHTOOLS_TEST_STATE_DIR").hash(&mut hash);
    }
    #[cfg(test)]
    std::env::current_exe().map_err(message)?.hash(&mut hash);
    Ok(format!("jchtools-exit-{:016x}", hash.finish()))
}

fn message(error: impl std::fmt::Display) -> String {
    format!("退出通信失败：{error}")
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn gate_name() -> Result<Vec<u16>, String> {
    Ok(wide(&format!(r"Local\{}", key()?)))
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
        if raw.is_null() {
            return Err(message(io::Error::last_os_error()));
        }
        // SAFETY: 紧随 CreateEventW 读取当前线程错误码。
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let guard = Self {
            // SAFETY: 成功创建的非空句柄唯一转交给守卫。
            _event: unsafe { OwnedHandle::from_raw_handle(raw) },
        };
        if existing {
            return Err("秒启工具箱正在退出".into());
        }
        Ok(guard)
    }
}

pub fn exiting() -> Result<bool, String> {
    let name = gate_name()?;
    // SAFETY: 名称有效且以零结尾，不继承句柄。
    let raw = unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.cast_signed()) {
            Ok(false)
        } else {
            Err(message(error))
        };
    }
    // SAFETY: 独占已打开的句柄，仅探测存在性。
    drop(unsafe { OwnedHandle::from_raw_handle(raw) });
    Ok(true)
}

fn pipe_name(key: &str, pid: u32) -> String {
    format!(r"\\.\pipe\{key}-{pid}")
}

/// 先发布管道再检查退出标记：要么进入本轮预检，要么不启动业务。
pub fn register(broker: bool) -> Result<bool, String> {
    let name = wide(&pipe_name(&key()?, std::process::id()));
    // SAFETY: 名称有效，单实例同步字节管道，拒绝远程连接。
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            8192,
            16,
            0,
            std::ptr::null(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(message(io::Error::last_os_error()));
    }
    // SAFETY: 将成功创建的管道唯一转交给 File。
    let pipe = unsafe { File::from_raw_handle(raw) };
    if exiting()? {
        return Ok(false);
    }
    *SERVER.lock().map_err(|_| "退出通道异常")? = Some(pipe);
    if broker {
        // 代理由截图宿主最后停止，不能在前台推理结束前随窗口停止。
        start_listener(true, |_| Ok(Vec::new()))?;
    }
    Ok(true)
}

type Reply = Result<Vec<String>, String>;

pub fn listen(handler: impl Fn(Phase) -> Reply + Send + 'static) -> Result<(), String> {
    start_listener(false, handler)
}

fn start_listener(
    broker: bool,
    handler: impl Fn(Phase) -> Reply + Send + 'static,
) -> Result<(), String> {
    let Some(mut pipe) = SERVER.lock().map_err(|_| "退出通道异常")?.take() else {
        return Ok(());
    };
    std::thread::Builder::new()
        .name("app-exit".into())
        .spawn(move || loop {
            let raw = pipe.as_raw_handle();
            // SAFETY: 同步管道在整个监听循环内有效。
            if unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } == 0
                && io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_PIPE_CONNECTED.cast_signed())
            {
                // SAFETY: 客户端可能在监听前断开，复位同一实例。
                unsafe { DisconnectNamedPipe(raw) };
                continue;
            }
            let mut pid = 0;
            // SAFETY: 已连接的本地管道，pid 是有效输出地址。
            if unsafe { GetNamedPipeClientProcessId(raw, &raw mut pid) } != 0
                && verified_process(pid, true).is_ok()
            {
                if let Err(error) = respond(&mut pipe, broker, &handler) {
                    tracing::warn!(%error,"托盘退出通信中断");
                }
            }
            // SAFETY: 释放当前连接，保留管道用于重试。
            unsafe { DisconnectNamedPipe(raw) };
        })
        .map_err(message)?;
    Ok(())
}

fn respond(pipe: &mut File, broker: bool, handler: &impl Fn(Phase) -> Reply) -> io::Result<()> {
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
    let committed = PAUSED.swap(true, Ordering::AcqRel);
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
            Err(error) => format!("E{}\n", error.replace(['\r', '\n'], " ")),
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
            pipe.write_all(format!("E{error}\n").as_bytes())?;
        } else {
            pipe.write_all(b"S\n")?;
        }
    } else {
        if !committed {
            PAUSED.store(false, Ordering::Release);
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

fn expected_exe(client: bool) -> Result<std::path::PathBuf, String> {
    let own = std::env::current_exe().map_err(message)?;
    let path = if cfg!(test) {
        own
    } else {
        own.with_file_name(if client {
            "snap-ocr-worker.exe"
        } else {
            "JchTools.exe"
        })
    };
    path.canonicalize().map_err(message)
}

fn verified_process(pid: u32, client: bool) -> Result<OwnedHandle, String> {
    // SAFETY: 只申请查询与等待权限，绝不按名称终止进程。
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return Err(message(io::Error::last_os_error()));
    }
    // SAFETY: 成功打开且唯一持有。
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut path = vec![0u16; 32768];
    let mut len = 32768;
    // SAFETY: 缓冲区容量与 len 相同，查询期间持有进程句柄。
    if unsafe { QueryFullProcessImageNameW(raw, 0, path.as_mut_ptr(), &raw mut len) } == 0 {
        return Err(message(io::Error::last_os_error()));
    }
    let peer = OsString::from_wide(&path[..len as usize]);
    if Path::new(&peer).canonicalize().map_err(message)? != expected_exe(client)?
        || process_key(raw)? != user_session_key()?
    {
        return Err("不属于当前安装或登录用户".into());
    }
    Ok(process)
}
