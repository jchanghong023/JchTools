//! 同安装、同会话的有界本地控制。只交换启动意图和状态，不传业务正文。
use super::{key, message, verified_process, wide};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
        INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    },
    System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        GetNamedPipeServerProcessId, PeekNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
    },
};

const LIMIT: usize = 4096;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub enum ControlEndpoint {
    Foreground,
    Background,
}

impl ControlEndpoint {
    fn pipe_name(self) -> Result<String, String> {
        let role = match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        };
        Ok(format!(r"\\.\pipe\{}-{role}", key()?))
    }

    pub fn owns_pid(self, pid: u32) -> bool {
        verified_process(pid, matches!(self, Self::Background)).is_ok()
    }

    /// 发布唯一实例；无所有权的入口只能向现有实例发请求。
    pub fn claim(self) -> Result<Option<ControlListener>, String> {
        let name = wide(&self.pipe_name()?);
        // SAFETY: 名称以零结束；管道是同步、本地、单实例且不可继承。
        let raw = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                8192,
                8192,
                0,
                std::ptr::null(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            // Windows 会把已达到上限的同名单实例管道报告为忙碌。
            return if matches!(
                error.raw_os_error().map(i32::cast_unsigned),
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)
            ) {
                Ok(None)
            } else {
                Err(message(error))
            };
        }
        // SAFETY: 成功返回的管道句柄由监听器唯一拥有。
        Ok(Some(ControlListener(unsafe { File::from_raw_handle(raw) })))
    }

    pub fn request(self, request: &str) -> Result<String, String> {
        self.request_with_timeout(request, RESPONSE_TIMEOUT)
    }

    pub fn activate(self, module: &str) -> Result<String, String> {
        // 首帧后的调用可能与后台冷启动并发。只在连接尚未建立时等待，不重放请求。
        self.request_with_timeout(module, Duration::from_secs(15))
    }

    pub fn request_with_timeout(self, request: &str, timeout: Duration) -> Result<String, String> {
        let span =
            tracing::info_span!("local_control", request_id = %crate::logging::new_operation_id());
        let _entered = span.enter();
        tracing::debug!("开始连接本地控制");
        let result = (|| {
            let deadline = Instant::now() + timeout;
            let name = self.pipe_name()?;
            let mut pipe = loop {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(&name)
                {
                    Ok(pipe) => break pipe,
                    Err(error)
                        if (error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed())
                            || (matches!(self, Self::Background)
                                && error.raw_os_error()
                                    == Some(ERROR_FILE_NOT_FOUND.cast_signed())))
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(error) => return Err(message(error)),
                }
            };
            let mut pid = 0;
            // SAFETY: 客户端管道有效，pid 是可写 DWORD。
            if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0 {
                return Err(message(io::Error::last_os_error()));
            }
            let _owner = verified_process(pid, matches!(self, Self::Background))?;
            if matches!(self, Self::Foreground) {
                use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
                // SAFETY: PID 已通过实际连接与安装身份核验；只有系统允许时授予前台切换权。
                unsafe { AllowSetForegroundWindow(pid) };
            }
            write_frame(&mut pipe, request)?;
            let response = read_frame(&mut pipe, deadline)?;
            // 收到响应后关闭连接，服务端方可复位同一个实例。
            if let Some(body) = response.strip_prefix('+') {
                Ok(body.to_owned())
            } else {
                Err(response.trim_start_matches('-').to_owned())
            }
        })();
        match &result {
            Ok(_) => tracing::debug!("本地控制请求完成"),
            Err(error) => tracing::warn!(%error, "本地控制请求失败"),
        }
        result
    }
}

pub struct ControlListener(File);

impl ControlListener {
    pub fn start(
        mut self,
        mut handle: impl FnMut(String) -> Result<String, String> + Send + 'static,
    ) -> Result<(), String> {
        std::thread::Builder::new()
            .name("local-control".into())
            .spawn(move || loop {
                let raw = self.0.as_raw_handle();
                // SAFETY: 监听器在整个连接与断开期间独占同一个有效句柄。
                let accepted = unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } != 0
                    || io::Error::last_os_error().raw_os_error()
                        == Some(ERROR_PIPE_CONNECTED.cast_signed());
                if accepted {
                    let mut pid = 0;
                    // SAFETY: 已连接的端点有效，pid 是可写 DWORD。
                    let known = unsafe { GetNamedPipeClientProcessId(raw, &raw mut pid) } != 0;
                    if known
                        && (verified_process(pid, false).is_ok()
                            || verified_process(pid, true).is_ok())
                    {
                        let result = read_frame(&mut self.0, Instant::now() + RESPONSE_TIMEOUT)
                            .and_then(&mut handle);
                        let reply = match result {
                            Ok(reply) => format!("+{reply}"),
                            Err(error) => format!("-{error}"),
                        };
                        if write_frame(&mut self.0, &reply).is_ok() {
                            // 客户端读完即关闭；恶意或故障对端不能永久占用监听器。
                            let _ = read_frame(&mut self.0, Instant::now() + RESPONSE_TIMEOUT);
                        }
                    } else {
                        tracing::warn!(peer_pid = pid, "拒绝不同安装或会话的本地控制请求");
                    }
                }
                // SAFETY: 复位同一管道，未成功连接时也只会返回错误。
                unsafe { DisconnectNamedPipe(raw) };
            })
            .map_err(message)?;
        Ok(())
    }
}

fn write_frame(pipe: &mut File, frame: &str) -> Result<(), String> {
    if frame.contains('\n') || frame.len() >= LIMIT {
        return Err("本地控制消息格式无效".into());
    }
    let mut buffer = frame.as_bytes().to_vec();
    buffer.push(b'\n');
    pipe.write_all(&buffer).map_err(message)
}

fn read_frame(pipe: &mut File, deadline: Instant) -> Result<String, String> {
    let mut result = Vec::new();
    let mut buffer = [0; LIMIT];
    while Instant::now() < deadline {
        let mut available = 0;
        // SAFETY: 只查询已缓冲字节；available 是可写 DWORD。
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
            return Err(message(io::Error::last_os_error()));
        }
        if available == 0 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let remaining = LIMIT - result.len();
        let count = pipe
            .read(&mut buffer[..remaining.min(available as usize)])
            .map_err(message)?;
        result.extend_from_slice(&buffer[..count]);
        if result.last() == Some(&b'\n') {
            result.pop();
            return String::from_utf8(result).map_err(message);
        }
        if result.len() == LIMIT || count == 0 {
            return Err("本地控制消息不完整或超限".into());
        }
    }
    Err("等待本地控制响应超时".into())
}
