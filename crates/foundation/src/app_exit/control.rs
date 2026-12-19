//! 同安装、同会话的有界本地控制。只交换启动意图和状态，不传业务正文。
use super::{
    available_bytes, create_single_pipe, key, message, start_pipe_listener, verified_process, wide,
};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::Pipes::GetNamedPipeServerProcessId,
    UI::WindowsAndMessaging::AllowSetForegroundWindow,
};

const LIMIT: usize = 4096;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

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
        verified_process(pid, matches!(self, Self::Background)).is_ok()
    }

    /// 发布唯一实例；无所有权的入口只能向现有实例发请求。
    pub fn claim(self) -> Result<Option<ControlListener>, String> {
        let name = wide(&self.pipe_name(&key()?));
        claim_pipe(create_single_pipe(&name, 8192)).map(|pipe| pipe.map(ControlListener))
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
            let name = self.pipe_name(&key()?);
            let mut pipe = self.open_with(deadline, || {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(&name)
            })?;
            let pid = server_pid(&pipe);
            self.request_connected(&mut pipe, request, deadline, pid, verified_process, |pid| {
                // SAFETY: PID 已通过实际连接与安装身份核验；只有系统允许时授予前台切换权。
                unsafe { AllowSetForegroundWindow(pid) };
            })
        })();
        match &result {
            Ok(_) => tracing::debug!("本地控制请求完成"),
            Err(error) => tracing::warn!(%error, "本地控制请求失败"),
        }
        result
    }

    fn request_connected<P>(
        self,
        pipe: &mut impl ControlPipe,
        request: &str,
        deadline: Instant,
        pid: io::Result<u32>,
        verify: impl FnOnce(u32, bool) -> Result<P, String>,
        allow_foreground: impl FnOnce(u32),
    ) -> Result<String, String> {
        let pid = pid.map_err(message)?;
        let _owner = verify(pid, matches!(self, Self::Background))?;
        if matches!(self, Self::Foreground) {
            allow_foreground(pid);
        }
        write_frame(pipe, request)?;
        let mut response = read_frame(pipe, deadline)?;
        // 收到响应后关闭连接，服务端方可复位同一个实例。
        match response.as_bytes().first() {
            Some(b'+') => {
                response.remove(0);
                Ok(response)
            }
            Some(b'-') => {
                response.remove(0);
                Err(response)
            }
            _ => Err("本地控制响应格式无效".into()),
        }
    }

    fn open_with<P>(
        self,
        deadline: Instant,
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
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(error) => return Err(message(error)),
            }
        }
    }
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
    let mut pid = 0;
    // SAFETY: 客户端管道有效，pid 是可写 DWORD。
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

pub struct ControlListener(File);

impl ControlListener {
    pub fn start(
        self,
        mut handle: impl FnMut(String) -> Result<String, String> + Send + 'static,
    ) -> Result<(), String> {
        start_pipe_listener(self.0, "local-control", move |pipe, pid| {
            serve_peer(pipe, pid, verified_process, &mut handle);
        })
    }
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

fn write_frame(pipe: &mut impl Write, frame: &str) -> Result<(), String> {
    if frame.contains('\n') || frame.len() >= LIMIT {
        return Err("本地控制消息格式无效".into());
    }
    let mut buffer = frame.as_bytes().to_vec();
    buffer.push(b'\n');
    pipe.write_all(&buffer).map_err(message)
}

trait ControlPipe: Write {
    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>>;
}

impl ControlPipe for File {
    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        let available = available_bytes(self)?;
        if available == 0 {
            return Ok(None);
        }
        let limit = buffer.len().min(available);
        self.read(&mut buffer[..limit]).map(Some)
    }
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
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut background = [
            Err(io::Error::from_raw_os_error(not_found)),
            Err(io::Error::from_raw_os_error(busy)),
            Ok("connected"),
        ]
        .into_iter();
        assert_eq!(
            ControlEndpoint::Background.open_with(deadline, || background.next().unwrap()),
            Ok("connected"),
        );

        for (endpoint, status) in [
            (ControlEndpoint::Foreground, not_found),
            (ControlEndpoint::Background, denied),
        ] {
            let mut first = Some(io::Error::from_raw_os_error(status));
            let result = endpoint.open_with(deadline, || {
                Err::<&str, _>(first.take().expect("不可重试的错误必须直接返回"))
            });
            assert_eq!(result, Err(message(io::Error::from_raw_os_error(status))));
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
            assert_eq!(result, status.map(str::to_owned).map_err(str::to_owned));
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
            assert_eq!(result, Err(expected));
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
            assert_eq!(result, Err(expected.into()));
            assert_eq!(pipe.outbound, sent);
        }
    }
}
