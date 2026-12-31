//! 截图 OCR 页：就绪/初始化流程、命名管道请求与热键映射接线（自 gui.rs 拆分）。
use super::settings::AssetChecks;
use super::{
    ensure_snap_supervisor, snap_ocr_assets, snap_send_command, wake_event_loop, AppWindow, Arc,
    ComponentHandle, Duration, Instant, Ordering, Path, Rc, RefCell, Result, SnapCommand,
    SnapMessage, State,
};
#[cfg(any(windows, test))]
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::AtomicBool;

/// 已安装资产只在工作线程校验；打开工具页不会联网。
pub(super) fn start_snap_readiness(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    drop(start_snap_readiness_job(ui, state, &SNAP_ASSETS));
}

fn start_snap_readiness_job(
    ui: &AppWindow,
    state: &RefCell<State>,
    backend: &'static SnapAssetBackend,
) -> Option<std::thread::JoinHandle<()>> {
    let job = prepare_snap_readiness(ui, state)?;
    Some(spawn_snap_assets_job(job, state, backend))
}

enum SnapAssetsJob {
    Readiness {
        generation: u64,
        root: Option<Arc<Path>>,
    },
    Initialize {
        generation: u64,
        cancel: Arc<AtomicBool>,
    },
}

impl SnapAssetsJob {
    fn run(
        self,
        check: impl FnOnce(Option<&Path>) -> Result<(), String>,
        initialize: impl FnOnce(&AtomicBool, &mut dyn FnMut(String)) -> Result<(), String>,
        mut publish: impl FnMut(SnapMessage),
    ) {
        match self {
            Self::Readiness { generation, root } => {
                jchtools_foundation::perf_span!("gui_snap_readiness");
                let result = check(root.as_deref());
                #[cfg(feature = "perf-tracing")]
                tracing::info!(
                    target: "perf",
                    event = "gui_snap_readiness_checked",
                    generation,
                    ok = result.is_ok(),
                );
                publish(SnapMessage::Readiness(generation, result));
            }
            Self::Initialize { generation, cancel } => {
                let result = initialize(&cancel, &mut |progress| {
                    publish(SnapMessage::Progress(generation, progress))
                });
                publish(snap_initialized(generation, &cancel, result));
            }
        }
    }
}

struct SnapAssetBackend {
    check_at: fn(&Path) -> Result<(), String>,
    check_default: fn() -> Result<(), String>,
    initialize: fn(&AtomicBool, &mut dyn FnMut(String)) -> Result<(), String>,
    wake: fn(),
}

const SNAP_ASSETS: SnapAssetBackend = SnapAssetBackend {
    check_at: snap_ocr_assets::readiness_at,
    check_default: snap_ocr_assets::readiness,
    initialize: |cancel, progress| snap_ocr_assets::initialize(cancel, progress),
    wake: wake_event_loop,
};

fn spawn_snap_assets(job: SnapAssetsJob, state: &RefCell<State>) {
    drop(spawn_snap_assets_job(job, state, &SNAP_ASSETS));
}

fn spawn_snap_assets_job(
    job: SnapAssetsJob,
    state: &RefCell<State>,
    backend: &'static SnapAssetBackend,
) -> std::thread::JoinHandle<()> {
    let sender = state.borrow().snap_sender.clone();
    #[cfg(feature = "perf-tracing")]
    let readiness = matches!(&job, SnapAssetsJob::Readiness { .. });
    #[cfg(feature = "perf-tracing")]
    let parent = readiness.then(tracing::Span::current);
    #[cfg(feature = "perf-tracing")]
    let _dispatch = readiness.then(|| {
        tracing::info_span!(
            target: jchtools_foundation::perf::TARGET,
            "gui_snap_readiness_dispatch"
        )
        .entered()
    });
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.as_ref().map(tracing::Span::enter);
        job.run(
            |root| match root {
                Some(root) => (backend.check_at)(root),
                None => (backend.check_default)(),
            },
            backend.initialize,
            |message| {
                let _ = sender.send(message);
                (backend.wake)();
            },
        );
    })
}

fn prepare_snap_readiness(ui: &AppWindow, state: &RefCell<State>) -> Option<SnapAssetsJob> {
    if ui.get_snap_initializing()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
    {
        return None;
    }
    let (generation, root) = {
        let state = &mut *state.borrow_mut();
        let generation = queue_snap_readiness(&mut state.asset_checks, &mut state.snap_generation)?;
        (generation, state.asset_checks.root.clone())
    };
    ui.set_snap_ready(false);
    ui.set_snap_asset_status("正在离线校验已安装组件…".into());
    ui.set_snap_asset_detail("".into());
    ui.set_snap_error("".into());
    Some(SnapAssetsJob::Readiness { generation, root })
}

fn queue_snap_readiness(checks: &mut AssetChecks, generation: &mut u64) -> Option<u64> {
    if checks.restoring() || checks.snap_pending {
        return None;
    }
    checks.snap_pending = true;
    *generation = generation.wrapping_add(1);
    Some(*generation)
}

fn supersede_snap_readiness(checks: &mut AssetChecks, generation: &mut u64) -> u64 {
    *generation = generation.wrapping_add(1);
    checks.snap_pending = false;
    *generation
}

fn prepare_snap_initialize(ui: &AppWindow, state: &RefCell<State>) -> Option<SnapAssetsJob> {
    if ui.get_snap_ready()
        || ui.get_snap_initializing()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
        || state.borrow().asset_checks.restoring()
    {
        return None;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let generation = {
        let state = &mut *state.borrow_mut();
        let generation =
            supersede_snap_readiness(&mut state.asset_checks, &mut state.snap_generation);
        state.snap_init_cancel = Some(cancel.clone());
        generation
    };
    ui.set_snap_ready(false);
    ui.set_snap_initializing(true);
    ui.set_snap_error("".into());
    ui.set_snap_asset_detail("".into());
    ui.set_snap_progress("正在准备组件…".into());
    ui.set_snap_asset_status("正在初始化可选组件…".into());
    Some(SnapAssetsJob::Initialize { generation, cancel })
}

fn snap_initialized(
    generation: u64,
    cancel: &std::sync::atomic::AtomicBool,
    result: Result<(), String>,
) -> SnapMessage {
    let result = if cancel.load(Ordering::Acquire) {
        Err("用户取消初始化".to_owned())
    } else {
        result
    };
    SnapMessage::Initialized(generation, result)
}

#[cfg(any(windows, test))]
pub(super) fn missing_snap_probe_pipe(command: &str, stage: &str, error_code: Option<i32>) -> bool {
    // 监督线程在复用服务前和等待启动时用 ping 探测，管道此时可能尚未创建。
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    command == "ping" && stage == "connect" && error_code == Some(ERROR_FILE_NOT_FOUND)
}

/// 后台控制请求的有界读取，避免服务挂起时界面一直等待。
#[cfg(windows)]
pub(super) const SNAP_PIPE_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(any(windows, test))]
const SNAP_PIPE_CONNECT_WINDOW: Duration = Duration::from_secs(2);

#[cfg(any(windows, test))]
pub(super) type PipeResult = (Result<serde_json::Value, String>, Option<i32>);

/// 每条请求打开独立管道连接；服务重启时无需保存失效句柄。
#[cfg(windows)]
pub(super) fn snap_pipe_exchange(
    pipe: &str,
    request: &serde_json::Value,
    read_timeout: Duration,
    authorize: impl FnOnce(u32) -> Result<(), String>,
) -> PipeResult {
    snap_pipe_exchange_with(
        pipe,
        request,
        read_timeout,
        || {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

            let mut options = std::fs::OpenOptions::new();
            options
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_IDENTIFICATION);
            connect_snap_pipe(|| options.open(pipe), Instant::now, std::thread::sleep)
        },
        authorize,
        read_snap_pipe,
    )
}

#[cfg(any(windows, test))]
fn connect_snap_pipe<T>(
    mut open: impl FnMut() -> io::Result<T>,
    mut now: impl FnMut() -> Instant,
    mut wait: impl FnMut(Duration),
) -> io::Result<T> {
    let deadline = now() + SNAP_PIPE_CONNECT_WINDOW;
    loop {
        // 服务只有一个管道实例；响应写出后，给服务留出断开并重新接入的窗口。
        let error = match open() {
            Err(error) if error.raw_os_error() == Some(231) => error,
            result => return result,
        };
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(error);
        }
        wait(remaining.min(Duration::from_millis(10)));
        if now() >= deadline {
            return Err(error);
        }
    }
}

#[cfg(any(windows, test))]
trait SnapPipe: Write {
    type Reader: Read + Send + 'static;
    fn server_pid(&self) -> u32;
    fn clone_reader(&self) -> io::Result<Self::Reader>;
    fn cancel_read(&self);
}

#[cfg(windows)]
impl SnapPipe for std::fs::File {
    type Reader = Self;

    fn server_pid(&self) -> u32 {
        use std::os::windows::io::AsRawHandle;
        let mut pid = 0;
        // SAFETY: 文件是有效连接句柄，pid 在同步查询期间有效。
        let _ = unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
                self.as_raw_handle().cast(),
                &raw mut pid,
            )
        };
        pid
    }

    fn clone_reader(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn cancel_read(&self) {
        cancel_pipe_io(self);
    }
}

#[cfg(any(windows, test))]
enum PipeRead {
    NotStarted(io::Error),
    Finished(io::Result<String>),
    TimedOut,
}

#[cfg(any(windows, test))]
fn read_snap_line(stream: impl Read) -> io::Result<String> {
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    Ok(response)
}

#[cfg(windows)]
fn read_snap_pipe(stream: impl Read + Send + 'static, timeout: Duration) -> PipeRead {
    read_snap_pipe_with(stream, timeout, jchtools_file_core::process::join_with_deadline)
}

#[cfg(any(windows, test))]
fn read_snap_pipe_with(
    stream: impl Read + Send + 'static,
    timeout: Duration,
    wait: impl FnOnce(
        std::thread::JoinHandle<io::Result<String>>,
        Duration,
    ) -> Option<io::Result<String>>,
) -> PipeRead {
    let reader_span = tracing::Span::current();
    let reader = std::thread::Builder::new()
        .name("snap-pipe-read".into())
        .spawn(move || {
            let _entered = reader_span.enter();
            read_snap_line(stream)
        });
    match reader {
        Ok(reader) => match wait(reader, timeout) {
            Some(result) => PipeRead::Finished(result),
            None => PipeRead::TimedOut,
        },
        Err(error) => PipeRead::NotStarted(error),
    }
}

#[cfg(any(windows, test))]
fn snap_pipe_exchange_with<P: SnapPipe>(
    pipe: &str,
    request: &serde_json::Value,
    read_timeout: Duration,
    connect: impl FnOnce() -> io::Result<P>,
    authorize: impl FnOnce(u32) -> Result<(), String>,
    receive: impl FnOnce(P::Reader, Duration) -> PipeRead,
) -> PipeResult {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "snap_control_client",
        "request",
        &operation_id,
    );
    let _entered = span.enter();
    let started = Instant::now();
    let command = request["command"]
        .as_str()
        .filter(|command| {
            matches!(
                *command,
                "ping"
                    | "get-state"
                    | "capture"
                    | "retry-load"
                    | "attach-main-exe"
                    | "save-settings"
                    | "save-autostart"
                    | "save-copy-settings"
                    | "check-updates"
            )
        })
        .unwrap_or("other");
    let _request =
        tracing::info_span!("control", request_id = %operation_id, attempt = 1).entered();
    // get-state 是监督线程每 500ms 的无变化心跳轮询，仅进 DEBUG；真实命令保留 INFO 逐请求证据。
    if command == "get-state" {
        tracing::debug!(
            event = "snap_control_request_started",
            command,
            pipe,
            connect_timeout_ms = SNAP_PIPE_CONNECT_WINDOW.as_millis() as u64,
            read_timeout_ms = u64::try_from(read_timeout.as_millis()).unwrap_or(u64::MAX),
            "截图控制请求开始"
        );
    } else {
        tracing::info!(
            event = "snap_control_request_started",
            command,
            pipe,
            connect_timeout_ms = SNAP_PIPE_CONNECT_WINDOW.as_millis() as u64,
            read_timeout_ms = u64::try_from(read_timeout.as_millis()).unwrap_or(u64::MAX),
            "截图控制请求开始"
        );
    }
    let mut stage = "connect";
    let mut peer_pid = 0_u32;
    let mut connect_error_code = None;
    let mut io_failure = None;
    let mut request_written = false;
    let mut response_received = false;
    let result = (|| {
        let mut io_error = |error: &std::io::Error| {
            io_failure = Some((error.kind(), error.raw_os_error()));
        };
        let mut stream = connect().map_err(|error| {
            connect_error_code = error.raw_os_error();
            io_error(&error);
            format!("无法连接截图服务：{error}")
        })?;
        peer_pid = stream.server_pid();
        stage = "authorize";
        authorize(peer_pid)?;
        stage = "encode";
        let mut payload =
            serde_json::to_vec(request).map_err(|error| format!("请求编码失败：{error}"))?;
        // 复用既有编码缓冲区附加低敏ID，不复制控制请求对象或修改业务字段。
        if request.is_object() {
            payload.pop();
            if payload.len() > 1 {
                payload.push(b',');
            }
            payload.extend_from_slice(b"\"diagnostic_id\":\"");
            payload.extend_from_slice(operation_id.as_bytes());
            payload.extend_from_slice(b"\"}");
        }
        payload.push(b'\n');
        stage = "send";
        stream
            .write_all(&payload)
            .inspect_err(&mut io_error)
            .map_err(|error| format!("发送服务请求失败：{error}"))?;
        request_written = true;
        stage = "flush";
        stream
            .flush()
            .inspect_err(&mut io_error)
            .map_err(|error| format!("刷新服务请求失败：{error}"))?;
        stage = "clone_connection";
        let read_stream = stream
            .clone_reader()
            .inspect_err(&mut io_error)
            .map_err(|error| format!("复制服务连接失败：{error}"))?;
        stage = "receive";
        let response = match receive(read_stream, read_timeout) {
            PipeRead::NotStarted(error) => {
                stage = "spawn_reader";
                io_error(&error);
                return Err(format!("启动响应读取线程失败：{error}"));
            }
            PipeRead::Finished(Ok(response)) => response,
            PipeRead::Finished(Err(error)) => {
                io_error(&error);
                return Err(format!("读取服务响应失败：{error}"));
            }
            PipeRead::TimedOut => {
                stage = "receive_timeout";
                stream.cancel_read();
                return Err(format!(
                    "截图服务响应超时（{read_timeout:.1?} 未返回）；请在设置页重试后台连接"
                ));
            }
        };
        if response.is_empty() {
            stage = "empty_response";
            return Err("截图服务未返回响应".into());
        }
        response_received = true;
        stage = "decode";
        serde_json::from_str::<serde_json::Value>(&response)
            .map_err(|error| format!("截图服务响应格式错误：{error}"))
    })();
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(response) => {
            if command == "get-state" {
                tracing::debug!(
                    event = "snap_control_request_completed",
                    command,
                    peer_pid,
                    elapsed_ms,
                    ok = response["ok"].as_bool(),
                    hotkey_available = response["hotkey_available"].as_bool(),
                    diagnostic_id_received = response["diagnostic_id"] == operation_id,
                    "截图控制请求完成"
                );
            } else {
                tracing::info!(
                    event = "snap_control_request_completed",
                    command,
                    peer_pid,
                    elapsed_ms,
                    ok = response["ok"].as_bool(),
                    hotkey_available = response["hotkey_available"].as_bool(),
                    diagnostic_id_received = response["diagnostic_id"] == operation_id,
                    "截图控制请求完成"
                );
            }
        }
        Err(_) if missing_snap_probe_pipe(command, stage, connect_error_code) => tracing::debug!(
            event = "snap_service_pipe_pending",
            command,
            stage,
            elapsed_ms,
            error_code = connect_error_code,
            "截图服务探测时管道尚未创建"
        ),
        Err(_) => tracing::warn!(
            event = "snap_control_request_failed",
            error_code = io_failure.and_then(|(_, code)| code),
            error_kind = ?io_failure.map(|(kind, _)| kind),
            command,
            stage,
            peer_pid,
            elapsed_ms,
            request_written,
            response_received,
            error_type = "control_ipc",
            "截图控制请求失败"
        ),
    }
    (result, connect_error_code)
}

#[cfg(windows)]
pub(super) fn snap_check_updates() -> Result<Option<String>, String> {
    snap_update_exchange("check-updates")?
        .map(|(_, response)| {
            response["update_operation_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "后台已响应，但没有确认本次更新操作编号".to_string())
        })
        .transpose()
}

#[cfg(windows)]
fn snap_update_exchange(
    command: &str,
) -> Result<Option<(std::os::windows::io::OwnedHandle, serde_json::Value)>, String> {
    let pipe = snap_ocr_assets::pipe_name()?;
    snap_update_request_with(
        command,
        |request, authorize| snap_pipe_exchange(&pipe, request, SNAP_PIPE_READ_TIMEOUT, authorize),
        identify_snap_worker,
        || std::env::current_exe().and_then(std::fs::canonicalize),
    )
}

#[cfg(windows)]
fn identify_snap_worker(
    pid: u32,
) -> Result<(std::os::windows::io::OwnedHandle, std::path::PathBuf), String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let (process, image) = identify_snap_worker_with(
        pid,
        |pid| {
            // SAFETY: 仅查询映像及等待已连接的管道进程，不继承句柄，不请求终止权限。
            let process =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | 0x0010_0000, 0, pid) };
            if process.is_null() {
                return None;
            }
            // SAFETY: 独占 OpenProcess 返回的句柄，作用域结束时 CloseHandle。
            Some(unsafe { OwnedHandle::from_raw_handle(process.cast()) })
        },
        |process, image, len| {
            // SAFETY: 句柄在调用期间有效，image 的容量与传入 len 一致。
            let queried = unsafe {
                QueryFullProcessImageNameW(
                    process.as_raw_handle().cast(),
                    0,
                    image.as_mut_ptr(),
                    len,
                )
            };
            queried != 0
        },
    )?;
    if !jchtools_foundation::process_identity::same_user_session(&process)? {
        return Err("截图后台不属于当前登录会话，未发送更新请求".into());
    }
    Ok((process, image))
}

#[cfg(windows)]
fn identify_snap_worker_with<T>(
    pid: u32,
    open: impl FnOnce(u32) -> Option<T>,
    query_image: impl FnOnce(&T, &mut [u16], &mut u32) -> bool,
) -> Result<(T, std::path::PathBuf), String> {
    use std::os::windows::ffi::OsStringExt;

    let process = open(pid).ok_or("无法确认截图后台身份")?;
    let mut image = vec![0_u16; 32_768];
    let mut len = image.len() as u32;
    if !query_image(&process, &mut image, &mut len) {
        return Err("无法读取截图后台映像，未发送更新请求".into());
    }
    let image = std::path::PathBuf::from(std::ffi::OsString::from_wide(&image[..len as usize]));
    Ok((process, image))
}

#[cfg(any(windows, test))]
fn snap_update_request_with<T>(
    command: &str,
    exchange: impl FnOnce(&serde_json::Value, &mut dyn FnMut(u32) -> Result<(), String>) -> PipeResult,
    mut identify: impl FnMut(u32) -> Result<(T, std::path::PathBuf), String>,
    mut resolve_main_exe: impl FnMut() -> io::Result<std::path::PathBuf>,
) -> Result<Option<(T, serde_json::Value)>, String> {
    let mut peer = None;
    let mut other_install = false;
    let (result, connect_error) = exchange(
        &serde_json::json!({"command": command}),
        &mut |pid| {
            let (process, image) = identify(pid)?;
            if !is_snap_worker_of_install(&image, &mut resolve_main_exe)? {
                other_install = true;
                return Err("截图后台不属于当前安装，未发送更新请求".into());
            }
            peer = Some(process);
            Ok(())
        },
    );
    snap_update_response(result, connect_error, other_install, peer)
}

#[cfg(any(windows, test))]
fn is_snap_worker_of_install(
    image: &std::path::Path,
    resolve_main_exe: impl FnOnce() -> io::Result<std::path::PathBuf>,
) -> Result<bool, String> {
    let worker = resolve_main_exe()
        .map_err(|error| format!("无法定位当前安装：{error}"))?
        .with_file_name(jchtools_foundation::app_identity::BACKGROUND_EXE);
    let image = image
        .canonicalize()
        .map_err(|error| format!("无法核实截图后台路径：{error}"))?;
    Ok(image == worker)
}

#[cfg(any(windows, test))]
fn snap_update_response<T>(
    result: Result<serde_json::Value, String>,
    connect_error: Option<i32>,
    other_install: bool,
    peer: Option<T>,
) -> Result<Option<(T, serde_json::Value)>, String> {
    if connect_error == Some(2) || other_install {
        return Ok(None);
    }
    let response = result?;
    if response["ok"] == true {
        Ok(peer.map(|peer| (peer, response)))
    } else {
        Err(response["error"]
            .as_str()
            .unwrap_or("截图后台没有接受此更新请求")
            .to_owned())
    }
}

/// 取消句柄上的未决同步 I/O（C-1）：读线程阻塞在复制句柄的 read_line 上，
/// 对原句柄调用 CancelIoEx 即可跨线程取消该未决读（两句柄指向同一管道实例）。
#[cfg(windows)]
fn cancel_pipe_io(stream: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::CancelIoEx;
    // SAFETY: stream 在调用期间存活且句柄有效；CancelIoEx 只取消该句柄关联管道
    // 实例上的未决 I/O（lpoverlapped 为空表示取消全部），不触碰其他资源；返回值
    // 仅指示是否存在未决 I/O，失败时读线程会随连接关闭自行退出，无需处理。
    unsafe {
        CancelIoEx(stream.as_raw_handle(), std::ptr::null());
    }
}

/// 热键录制时 Shift+数字行/标点在 US 布局下的反向映射表（E-4）：带 Shift 的按键
/// 事件文本是布局映射后的符号（如 Shift+7 → "&"），录制必须还原回基础键。
/// 本表必须与 apps/background 侧录制逻辑的同一映射逐对保持一致
/// （US 布局主键区 Shift 符号共 21 对：数字行 10 对 + 标点 11 对）。
pub(super) const SNAP_SHIFT_SYMBOL_BASE: [(char, char); 21] = [
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('~', '`'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
];

/// 录制主键归一化（E-4）：取单字符文本为主键；Shift 按下且主键为布局符号时
/// 反向映射回基础键（"&" → '7'），其余原样返回。多字符文本（输入法组合等）返回 None。
pub(super) fn normalize_recorded_primary_key(text: &str, shift: bool) -> Option<char> {
    let code = text
        .chars()
        .next()
        .filter(|_| text.chars().nth(1).is_none())?;
    if !shift {
        return Some(code);
    }
    Some(
        SNAP_SHIFT_SYMBOL_BASE
            .iter()
            .find_map(|(symbol, base)| (*symbol == code).then_some(*base))
            .unwrap_or(code),
    )
}

fn recorded_hotkey(key: &str, control: bool, alt: bool, shift: bool, meta: bool) -> Option<String> {
    if !(control || alt || shift || meta) {
        return None;
    }
    let code = normalize_recorded_primary_key(key, shift)?;
    let mut combination = String::with_capacity(24);
    if control {
        combination.push_str("Ctrl+");
    }
    if alt {
        combination.push_str("Alt+");
    }
    if shift {
        combination.push_str("Shift+");
    }
    if meta {
        combination.push_str("Win+");
    }
    if code.is_ascii_alphanumeric() {
        combination.push(code.to_ascii_uppercase());
    } else if let Some(number) = (code as u32)
        .checked_sub(char::from(slint::platform::Key::F1) as u32)
        .filter(|number| *number < 24)
    {
        // 函数键编码从 F1 连续排列。
        combination.push('F');
        combination.push_str(&(number + 1).to_string());
    } else {
        combination.push_str(snap_named_hotkey(code)?);
    }
    Some(combination)
}

fn snap_named_hotkey(code: char) -> Option<&'static str> {
    use slint::platform::Key;
    [
        (Key::Backspace, "Backspace"),
        (Key::Tab, "Tab"),
        (Key::Return, "Return"),
        (Key::Escape, "Escape"),
        (Key::Space, "Space"),
        (Key::PageUp, "PageUp"),
        (Key::PageDown, "PageDown"),
        (Key::End, "End"),
        (Key::Home, "Home"),
        (Key::LeftArrow, "Left"),
        (Key::UpArrow, "Up"),
        (Key::RightArrow, "Right"),
        (Key::DownArrow, "Down"),
        (Key::Insert, "Insert"),
        (Key::Delete, "Delete"),
    ]
    .into_iter()
    .find_map(|(special, label)| (char::from(special) == code).then_some(label))
}

/// 十进制 KB 精确换算为整数个字节，不使用浮点近似。
pub(super) fn parse_copy_kb(input: &str) -> Result<usize, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("请输入最大图片大小（KB）".into());
    }
    if input.starts_with('-') {
        return Err("最大图片大小必须大于 0".into());
    }
    let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || (input.contains('.') && fraction.is_empty())
    {
        return Err("最大图片大小必须是十进制数字（KB），不支持指数或其他字符".into());
    }
    let overflow = || "最大图片大小换算为字节后超出支持范围".to_owned();
    let whole = whole.bytes().try_fold(0_usize, |value, digit| {
        value
            .checked_mul(10)
            .and_then(|value| value.checked_add(usize::from(digit - b'0')))
            .ok_or_else(overflow)
    })?;
    let mut fractional_bytes = 0_usize;
    for (index, digit) in fraction.bytes().enumerate() {
        if index < 3 {
            fractional_bytes = fractional_bytes * 10 + usize::from(digit - b'0');
        } else if digit != b'0' {
            return Err("最大图片大小必须能精确换算为整数个字节（1 字节 = 0.001 KB）".into());
        }
    }
    for _ in fraction.len()..3 {
        fractional_bytes *= 10;
    }
    let bytes = whole
        .checked_mul(1000)
        .and_then(|value| value.checked_add(fractional_bytes))
        .ok_or_else(overflow)?;
    if bytes == 0 {
        return Err("最大图片大小必须大于 0".into());
    }
    Ok(bytes)
}

pub(super) fn format_copy_kb(bytes: usize) -> String {
    let whole = bytes / 1000;
    let fraction = bytes % 1000;
    if fraction == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{fraction:03}")
            .trim_end_matches('0')
            .to_owned()
    }
}

fn snap_copy_settings_request(
    hotkey_draft: &str,
    size_kb: &str,
) -> Result<serde_json::Value, String> {
    let max_image_bytes = parse_copy_kb(size_kb)?;
    Ok(serde_json::json!({
        "command": "save-copy-settings",
        "copy_hotkey": hotkey_draft,
        "max_image_bytes": max_image_bytes,
    }))
}

fn snap_asset_action(ui: &AppWindow, state: &RefCell<State>) -> Option<SnapAssetsJob> {
    if state.borrow().asset_checks.restoring() {
        state.borrow_mut().asset_checks.snap_action_pending = true;
        ui.set_snap_asset_status("正在恢复设置，完成后检查组件…".into());
        None
    } else if ui.get_snap_ready() {
        prepare_snap_readiness(ui, state)
    } else {
        prepare_snap_initialize(ui, state)
    }
}

fn cancel_snap_initialization(ui: Option<&AppWindow>, state: &RefCell<State>) {
    // 即使窗口已关闭，仍须令外部初始化尽快停止。
    if let Some(cancel) = &state.borrow().snap_init_cancel {
        cancel.store(true, Ordering::Release);
    }
    if let Some(ui) = ui {
        ui.set_snap_asset_status("正在取消初始化…".into());
    }
}

fn snap_connect(ui: &AppWindow, migrating: bool) -> bool {
    if migrating {
        ui.set_snap_service_status("正在恢复运行目录，完成后可重试连接截图服务".into());
        false
    } else {
        ui.set_snap_request_pending(true);
        ui.set_snap_service_status("正在连接截图服务…".into());
        true
    }
}

fn apply_recorded_hotkey(
    ui: &AppWindow,
    key: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
) {
    let Some(combination) = recorded_hotkey(key, control, alt, shift, meta) else {
        return;
    };
    finish_recording(ui, combination.into());
}

#[cfg(any(windows, test))]
fn receive_registered_shortcut(ui: &AppWindow, session: usize, copy: bool, reply: usize) {
    if reply & !1 != session || copy != ui.get_snap_copy_recording() {
        return;
    }
    let key = if reply & 1 == 0 {
        ui.get_snap_hotkey()
    } else {
        ui.get_snap_copy_hotkey()
    };
    finish_recording(ui, key);
}

fn finish_recording(ui: &AppWindow, combination: slint::SharedString) {
    if ui.get_snap_copy_recording() {
        ui.set_snap_copy_recording(false);
        if combination == ui.get_snap_hotkey() {
            ui.set_snap_copy_settings_error("与截图识别热键冲突，请录制其他组合。".into());
            return;
        }
        ui.set_snap_copy_hotkey_draft(combination);
        ui.set_snap_copy_settings_error("".into());
    } else if ui.get_snap_recording() {
        ui.set_snap_recording(false);
        if combination == ui.get_snap_copy_hotkey() {
            ui.set_snap_record_error("与截图复制热键冲突，请录制其他组合。".into());
            return;
        }
        ui.set_snap_hotkey_draft(combination);
        ui.set_snap_record_error("".into());
    } else {
        return;
    }
    ui.set_snap_error("".into());
}

#[cfg(windows)]
fn wire_registered_shortcuts(ui: &AppWindow) {
    use slint::winit_030::{
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
        WinitWindowAccessor,
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{RemovePropW, SetPropW},
    };

    let timer = slint::Timer::default();
    let generation = std::cell::Cell::new(0usize);
    let weak = ui.as_weak();
    ui.on_snap_recorder_changed(move || {
        timer.stop();
        let Some(ui) = weak.upgrade() else { return };
        let window = ui.window().with_winit_window(|window| match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
            _ => None,
        }).flatten();
        let copy = ui.get_snap_copy_recording();
        let fail = || {
            ui.set_snap_recording(false);
            ui.set_snap_copy_recording(false);
            let error = "无法开启热键录制，请重新打开窗口后再试。";
            if copy {
                ui.set_snap_copy_settings_error(error.into());
            } else {
                ui.set_snap_record_error(error.into());
            }
        };
        let Ok(names) = snap_ocr_assets::RecorderProperties::current() else {
            if copy || ui.get_snap_recording() {
                tracing::error!(event = "snap_recording_identity_failed", "无法确定本安装录制窗口标识");
                fail();
            }
            return;
        };
        if let Some(hwnd) = window {
            // SAFETY: 属性只存整数，移除时无需释放对象；窗口销毁后属性也随之失效。
            unsafe {
                RemovePropW(hwnd, names.recording.as_ptr());
                RemovePropW(hwnd, names.recorded.as_ptr());
            }
        }
        if !copy && !ui.get_snap_recording() {
            return;
        }
        // 偶数标识本次录制，返回值最低位区分复制和识别，丢弃上次取消后的迟到消息。
        let session = generation.get().wrapping_add(2).max(2);
        generation.set(session);
        let Some(hwnd) = window.filter(|&hwnd| {
            // SAFETY: 窗口属于本 UI 线程，静态属性名以 NUL 结尾，值不作为指针解引用。
            unsafe { SetPropW(hwnd, names.recording.as_ptr(), session as _) != 0 }
        }) else {
            tracing::error!(event = "snap_recording_start_failed", window = window.is_some(),
                error = %std::io::Error::last_os_error(), "无法开启截图热键录制");
            return fail();
        };
        let target = ui.as_weak();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(40), move || {
            let Some(ui) = target.upgrade() else { return };
            // SAFETY: 仅从录制窗口取走一次性整数回执，未收到时返回空值。
            let reply = unsafe { RemovePropW(hwnd, names.recorded.as_ptr()) } as usize;
            receive_registered_shortcut(&ui, session, copy, reply);
        });
    });
}

pub(super) enum SnapPreferenceChange<'a> {
    Login(bool),
    Hotkey(&'a str),
}

pub(super) fn submit_preference_save(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    change: SnapPreferenceChange<'_>,
) {
    if !settings_save_allowed(ui, state) {
        return;
    }
    use jchtools_ui::SnapPreferenceSave;
    let (command, saving) = match change {
        SnapPreferenceChange::Login(enabled) => (SnapCommand::SaveLogin(enabled), SnapPreferenceSave::Login),
        SnapPreferenceChange::Hotkey(hotkey) => (
            SnapCommand::Request(serde_json::json!({"command": "save-settings", "hotkey": hotkey})),
            SnapPreferenceSave::Hotkey,
        ),
    };
    if snap_send_command(state, command) {
        ui.set_snap_preference_save(saving);
        ui.set_snap_request_pending(true);
    } else {
        ui.set_snap_error("后台连接已断开，未提交设置保存请求".into());
    }
}

fn settings_save_allowed(ui: &AppWindow, state: &RefCell<State>) -> bool {
    ui.get_snap_preference_save() == jchtools_ui::SnapPreferenceSave::Idle
        && !ui.get_snap_copy_saving()
        && !state.borrow().close_after
        && !super::exit_paused()
        && !super::exit_stopping()
}

fn prepare_snap_copy_settings(ui: &AppWindow) -> Option<serde_json::Value> {
    let request = match snap_copy_settings_request(
        ui.get_snap_copy_hotkey_draft().as_str(),
        ui.get_snap_max_image_kb_draft().as_str(),
    ) {
        Ok(request) => request,
        Err(error) => {
            ui.set_snap_copy_settings_error(error.into());
            return None;
        }
    };
    ui.set_snap_copy_settings_error("".into());
    ui.set_snap_copy_saving(true);
    ui.set_snap_copy_confirming(false);
    ui.set_snap_request_pending(true);
    Some(request)
}

pub(super) fn wire_snap_ocr(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    #[cfg(windows)]
    wire_registered_shortcuts(ui);
    wire_snap_ocr_with(ui, state, spawn_snap_assets);
}

fn wire_snap_ocr_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    start_assets: impl Fn(SnapAssetsJob, &RefCell<State>) + 'static,
) {
    let weak = ui.as_weak();
    let state_init = state.clone();
    ui.on_snap_initialize(move || {
        if let Some(ui) = weak.upgrade() {
            if let Some(job) = snap_asset_action(&ui, &state_init) {
                start_assets(job, &state_init);
            }
        }
    });
    let weak = ui.as_weak();
    let state_cancel = state.clone();
    ui.on_snap_cancel_initialize(move || {
        cancel_snap_initialization(weak.upgrade().as_ref(), &state_cancel);
    });
    let weak = ui.as_weak();
    let state_connect = state.clone();
    ui.on_snap_connect(move || {
        if let Some(ui) = weak.upgrade() {
            if snap_connect(&ui, state_connect.borrow().asset_checks.migration_pending()) {
                ensure_snap_supervisor(&state_connect);
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_snap_record_key(move |key, control, alt, shift, meta| {
        let Some(ui) = weak.upgrade() else { return };
        apply_recorded_hotkey(&ui, key.as_str(), control, alt, shift, meta);
    });
    let weak = ui.as_weak();
    let state_save = state.clone();
    ui.on_snap_save_settings(move || {
        if let Some(ui) = weak.upgrade() {
            submit_preference_save(
                &ui,
                &state_save,
                SnapPreferenceChange::Hotkey(ui.get_snap_hotkey_draft().as_str()),
            );
        }
    });
    let weak = ui.as_weak();
    let state_copy_save = state.clone();
    ui.on_snap_save_copy_settings(move || {
        let Some(ui) = weak.upgrade() else { return };
        if settings_save_allowed(&ui, &state_copy_save) {
            if let Some(request) = prepare_snap_copy_settings(&ui) {
                if !snap_send_command(&state_copy_save, SnapCommand::Request(request)) {
                    ui.set_snap_copy_saving(false);
                    ui.set_snap_request_pending(false);
                    ui.set_snap_copy_settings_error("后台连接已断开，未提交图片复制设置".into());
                }
            }
        }
    });
    let weak = ui.as_weak();
    let state_retry = state.clone();
    ui.on_snap_retry_load(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_request_pending(true);
            snap_send_command(
                &state_retry,
                SnapCommand::Request(serde_json::json!({"command": "retry-load"})),
            );
        }
    });
    let weak = ui.as_weak();
    let state_capture = state.clone();
    ui.on_snap_capture(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_request_pending(true);
            snap_send_command(
                &state_capture,
                SnapCommand::Request(serde_json::json!({"command": "capture"})),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::{control, model_fixture::model, ui_pump::UiPump, EventSender, SnapRequestKind};
    use super::*;
    use serde_json::{json, Value};
    use std::cell::Cell;
    use std::io::Cursor;
    use std::sync::mpsc::{self, Receiver};

    struct SnapFixture {
        ui: AppWindow,
        state: Rc<RefCell<State>>,
        pump: UiPump,
        requests: Receiver<SnapCommand>,
        assets: Receiver<SnapAssetsJob>,
    }

    impl SnapFixture {
        fn new() -> Self {
            let ui = model();
            let state = Rc::new(RefCell::new(super::super::run::initial_state()));
            let (commands, requests) = mpsc::channel();
            state.borrow_mut().snap_commands = Some(commands);
            let (start_assets, assets) = mpsc::channel();
            wire_snap_ocr_with(&ui, &state, move |job, _| start_assets.send(job).unwrap());
            let (out, input) = control::event_channel();
            let pump = UiPump::new(input, state.clone(), EventSender::new(out));
            Self {
                ui,
                state,
                pump,
                requests,
                assets,
            }
        }

        fn apply(&self, message: SnapMessage) {
            self.state.borrow().snap_sender.send(message).unwrap();
            self.pump.apply_snap_messages(&self.ui);
        }

        fn request(&self) -> Value {
            let SnapCommand::Request(request) = self.requests.try_recv().unwrap() else {
                panic!("预期截图控制请求");
            };
            request
        }
    }

    #[test]
    fn snapshot_restoration_defers_installation_and_service_connection() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        fixture.state.borrow_mut().asset_checks = AssetChecks::startup_pending();

        ui.invoke_snap_initialize();
        assert!(fixture.state.borrow().asset_checks.snap_action_pending);
        assert!(ui.get_snap_asset_status().contains("正在恢复设置"));
        assert!(!ui.get_snap_initializing());
        assert!(fixture.assets.try_recv().is_err());
        assert!(prepare_snap_readiness(ui, &fixture.state).is_none());
        assert!(prepare_snap_initialize(ui, &fixture.state).is_none());

        ui.invoke_snap_connect();
        assert!(!ui.get_snap_request_pending());
        assert!(ui
            .get_snap_service_status()
            .contains("完成后可重试"));
        assert!(fixture.requests.try_recv().is_err());

        fixture.state.borrow_mut().asset_checks = AssetChecks::default();
        ui.invoke_snap_connect();
        assert_eq!(ui.get_snap_service_status(), "正在连接截图服务…");
        assert!(matches!(
            fixture.requests.try_recv(),
            Ok(SnapCommand::Ensure)
        ));
        fixture.apply(SnapMessage::Service(Err("后台连接失败".into()), SnapRequestKind::Requested));
        assert!(!ui.get_snap_request_pending());
        assert!(!ui.get_snap_connected());
        assert_eq!(ui.get_snap_error(), "后台连接失败");
    }

    #[test]
    fn ready_assets_recheck_offline_without_reinstall_and_coalesce_refreshes() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_ready(true);
        ui.set_snap_asset_detail("上次校验详情".into());
        ui.set_snap_error("上次错误".into());
        ui.set_convert_runtime_saving(true);
        ui.invoke_snap_initialize();
        assert!(fixture.assets.try_recv().is_err());
        assert!(ui.get_snap_ready());

        static LOCAL_ASSETS: SnapAssetBackend = SnapAssetBackend {
            // readiness_at 首先检查用户资产根；这里只实际校验隔离目录的截图成员。
            check_at: |root| jchtools_xberg::xberg_runtime::validate_assets(root, "snapshot"),
            check_default: || panic!("已恢复的目录不能回退到用户资产根"),
            initialize: |_, _| panic!("已安装资产只准离线校验"),
            wake: || (),
        };
        ui.set_convert_runtime_saving(false);
        let empty_runtime = tempfile::tempdir().unwrap();
        fixture.state.borrow_mut().asset_checks.root = Some(Arc::from(empty_runtime.path()));
        start_snap_readiness_job(ui, &fixture.state, &LOCAL_ASSETS)
            .unwrap()
            .join()
            .unwrap();
        assert!(!ui.get_snap_ready());
        assert!(!ui.get_snap_initializing());
        assert!(ui.get_snap_asset_status().contains("离线校验"));
        assert!(ui.get_snap_error().is_empty() && ui.get_snap_asset_detail().is_empty());
        assert!(start_snap_readiness_job(ui, &fixture.state, &LOCAL_ASSETS).is_none());
        fixture.pump.apply_snap_messages(ui);
        assert!(!ui.get_snap_ready());
        assert!(!ui.get_snap_initializing());
        let detail = ui.get_snap_asset_detail();
        assert!(detail.contains("缺失"));
        assert!(detail.contains(&empty_runtime.path().display().to_string()));
    }

    #[test]
    fn installation_reports_progress_then_cancellation_despite_external_success() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        static STARTUP_ASSETS: SnapAssetBackend = SnapAssetBackend {
            check_at: |_| panic!("尚未恢复任何显式目录"),
            check_default: || Ok(()),
            initialize: |_, _| panic!("就绪检查不得安装"),
            wake: || (),
        };
        start_snap_readiness_job(ui, &fixture.state, &STARTUP_ASSETS)
            .unwrap()
            .join()
            .unwrap();

        ui.set_convert_initializing(true);
        ui.invoke_snap_initialize();
        assert!(!ui.get_snap_initializing() && fixture.assets.try_recv().is_err());
        ui.set_convert_initializing(false);
        ui.invoke_snap_initialize();
        let job = fixture.assets.try_recv().unwrap();
        assert!(ui.get_snap_initializing());
        assert!(ui.get_snap_progress().contains("正在准备组件"));
        ui.invoke_snap_initialize();
        assert!(fixture.assets.try_recv().is_err());

        fixture.pump.apply_snap_messages(ui);
        assert!(!ui.get_snap_ready() && ui.get_snap_initializing());
        job.run(
            |_| panic!("主动初始化不走离线检查"),
            |cancel, progress| {
                progress("正在核对资产".into());
                assert_eq!(ui.get_snap_progress(), "正在核对资产");
                ui.invoke_snap_cancel_initialize();
                assert!(ui.get_snap_asset_status().contains("正在取消初始化"));
                assert!(cancel.load(Ordering::Acquire));
                Ok(())
            },
            |message| fixture.apply(message),
        );
        assert!(!ui.get_snap_initializing() && !ui.get_snap_ready());
        assert!(ui.get_snap_asset_status().contains("初始化已取消"));
        assert!(ui.get_snap_error().is_empty());
        ui.invoke_snap_initialize();
        let retry = fixture.assets.try_recv().unwrap();
        static RETRY_ASSETS: SnapAssetBackend = SnapAssetBackend {
            check_at: |_| panic!("主动初始化不走离线检查"),
            check_default: || panic!("主动初始化不走离线检查"),
            initialize: |cancel, progress| {
                assert!(!cancel.load(Ordering::Acquire));
                progress("正在复核".into());
                Err("组件校验失败".into())
            },
            wake: || (),
        };
        spawn_snap_assets_job(retry, &fixture.state, &RETRY_ASSETS)
            .join()
            .unwrap();
        fixture.pump.apply_snap_messages(ui);
        assert!(!ui.get_snap_initializing());
        assert_eq!(ui.get_snap_error(), "组件校验失败");
    }

    #[test]
    fn recording_the_other_screenshot_shortcut_rejects_both_conflicts_without_changing_drafts() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_hotkey("Ctrl+Alt+O".into());
        ui.set_snap_copy_hotkey("Ctrl+Alt+C".into());
        ui.set_snap_hotkey_draft("Alt+T".into());
        ui.set_snap_copy_hotkey_draft("Alt+P".into());
        ui.set_snap_copy_recording(true);
        ui.invoke_snap_record_key("o".into(), true, true, false, false);
        assert!(!ui.get_snap_copy_recording());
        assert_eq!(ui.get_snap_copy_hotkey_draft(), "Alt+P");
        assert!(ui.get_snap_copy_settings_error().contains("冲突"));
        ui.set_snap_recording(true);
        ui.invoke_snap_record_key("c".into(), true, true, false, false);
        assert!(!ui.get_snap_recording());
        assert_eq!(ui.get_snap_hotkey_draft(), "Alt+T");
        assert!(ui.get_snap_record_error().contains("冲突"));
        assert_eq!(ui.get_snap_hotkey(), "Ctrl+Alt+O");
        assert_eq!(ui.get_snap_copy_hotkey(), "Ctrl+Alt+C");
    }

    #[test]
    fn registered_shortcut_reply_respects_cancellation_and_the_current_recording() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_hotkey("Alt+F2".into());
        ui.set_snap_copy_hotkey("Alt+F3".into());
        ui.set_snap_hotkey_draft("Alt+T".into());
        ui.set_snap_recording(true);
        receive_registered_shortcut(ui, 4, false, 3);
        assert!(ui.get_snap_recording());
        receive_registered_shortcut(ui, 4, false, 5);
        assert!(!ui.get_snap_recording());
        assert!(ui.get_snap_record_error().contains("冲突"));
        receive_registered_shortcut(ui, 4, false, 4);
        assert_eq!(ui.get_snap_hotkey_draft(), "Alt+T");
        ui.set_snap_copy_recording(true);
        receive_registered_shortcut(ui, 6, true, 6);
        assert!(!ui.get_snap_copy_recording());
        assert!(ui.get_snap_copy_settings_error().contains("冲突"));
        ui.set_snap_recording(true);
        receive_registered_shortcut(ui, 8, false, 8);
        assert_eq!(ui.get_snap_hotkey_draft(), "Alt+F2");
        assert!(ui.get_snap_record_error().is_empty());
    }

    #[test]
    fn recording_a_copy_hotkey_does_not_overwrite_the_capture_hotkey() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_hotkey_draft("Alt+C".into());
        ui.set_snap_copy_hotkey_draft("Alt+P".into());
        ui.set_snap_copy_recording(true);
        ui.set_snap_copy_settings_error("原来的参数错误".into());
        ui.invoke_snap_record_key("输入法".into(), true, false, false, false);
        assert!(ui.get_snap_copy_recording());
        assert_eq!(ui.get_snap_copy_hotkey_draft(), "Alt+P");
        ui.invoke_snap_record_key("&".into(), true, false, true, false);
        assert!(!ui.get_snap_copy_recording());
        assert_eq!(ui.get_snap_copy_hotkey_draft(), "Ctrl+Shift+7");
        assert_eq!(ui.get_snap_hotkey_draft(), "Alt+C");
        assert!(ui.get_snap_copy_settings_error().is_empty());

        ui.set_snap_recording(true);
        ui.set_snap_error("旧错误".into());
        ui.invoke_snap_record_key("q".into(), true, true, false, false);
        assert!(!ui.get_snap_recording());
        assert_eq!(ui.get_snap_hotkey_draft(), "Ctrl+Alt+Q");
        assert_eq!(ui.get_snap_copy_hotkey_draft(), "Ctrl+Shift+7");
        assert!(ui.get_snap_error().is_empty());
    }

    #[test]
    fn rejected_copy_limit_leaves_confirmation_open_until_save_begins() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_copy_confirming(true);
        ui.set_snap_max_image_kb_draft("0.0001".into());
        ui.invoke_snap_save_copy_settings();
        assert!(ui.get_snap_copy_confirming());
        assert!(!ui.get_snap_request_pending() && !ui.get_snap_copy_saving());
        assert!(ui.get_snap_copy_settings_error().contains("整数个字节"));
        assert!(fixture.requests.try_recv().is_err());

        ui.set_snap_max_image_kb_draft("0.001".into());
        ui.set_snap_copy_hotkey_draft("Ctrl+P".into());
        ui.invoke_snap_save_copy_settings();
        assert_eq!(fixture.request(), json!({
            "command": "save-copy-settings", "max_image_bytes": 1, "copy_hotkey": "Ctrl+P",
        }));
        assert!(!ui.get_snap_copy_confirming());
        assert!(ui.get_snap_request_pending() && ui.get_snap_copy_saving());
        assert!(ui.get_snap_copy_settings_error().is_empty());
        fixture.apply(SnapMessage::Service(
            Ok(json!({"ok": false, "copy_settings_error": "热键已被占用"})),
            SnapRequestKind::CopySave,
        ));
        assert!(!ui.get_snap_request_pending() && !ui.get_snap_copy_saving());
        assert_eq!(ui.get_snap_copy_settings_error(), "热键已被占用");
        assert_eq!(ui.get_snap_copy_hotkey_draft(), "Ctrl+P");
        assert_eq!(ui.get_snap_max_image_kb_draft(), "0.001");
    }

    #[test]
    fn saving_the_hotkey_uses_its_own_draft_even_when_settings_are_active() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_hotkey("Alt+C".into());
        ui.set_snap_hotkey_draft("Ctrl+C".into());
        ui.set_snap_autostart_draft(true);

        ui.set_active_page(super::super::PageKey::Settings);
        ui.invoke_snap_save_settings();
        assert!(ui.get_snap_request_pending());
        assert_eq!(fixture.request(), json!({
            "command": "save-settings", "hotkey": "Ctrl+C",
        }));
        fixture.apply(SnapMessage::Service(
            Ok(json!({"ok": false, "error": "热键已被占用"})),
            SnapRequestKind::HotkeySave,
        ));
        assert!(!ui.get_snap_request_pending());
        assert_eq!(ui.get_snap_hotkey(), "Alt+C");
        assert_eq!(ui.get_snap_hotkey_draft(), "Ctrl+C");
        assert!(!ui.get_snap_autostart());
    }

    #[test]
    fn hotkey_save_waits_for_its_acknowledgement_and_the_late_tray_commit() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_hotkey("Alt+C".into());
        ui.set_snap_hotkey_draft("Ctrl+C".into());
        ui.invoke_snap_save_settings();
        let command = SnapCommand::Request(fixture.request());
        let (ack, kind) = super::super::run_snap_command(
            command,
            || panic!("保存热键不会启动后台"),
            |_| Ok(json!({"ok": true, "settings_pending": true, "hotkey": "Alt+C"})),
            || Ok(()),
        );

        for kind in [SnapRequestKind::Background, SnapRequestKind::Requested] {
            fixture.apply(SnapMessage::Service(
                Ok(json!({"ok": true, "settings_pending": false, "hotkey": "Alt+C"})),
                kind,
            ));
            assert!(ui.get_snap_request_pending(), "旧请求不能完成新的保存");
            assert_eq!(ui.get_snap_hotkey(), "Alt+C");
        }
        fixture.apply(SnapMessage::Service(ack, kind));
        assert!(ui.get_snap_request_pending(), "受理还不等于托盘已注册");
        assert_eq!(ui.get_snap_hotkey(), "Alt+C");
        fixture.state.borrow_mut().close_after = true;
        let can_close = || super::super::ui_state::take_close_after_if_idle(ui, &fixture.state);
        assert!(!can_close());

        fixture.apply(SnapMessage::Service(
            Ok(json!({"ok": true, "settings_pending": false, "hotkey": "Ctrl+C"})),
            SnapRequestKind::Background,
        ));
        assert!(!ui.get_snap_request_pending());
        assert_eq!(ui.get_snap_hotkey(), "Ctrl+C");
        assert!(can_close());
    }

    #[test]
    fn unavailable_save_channel_does_not_leave_screenshot_settings_waiting() {
        let fixture = SnapFixture::new();
        drop(fixture.requests);
        fixture.ui.invoke_snap_save_settings();
        assert!(!fixture.ui.get_snap_request_pending());
        assert!(fixture.ui.get_snap_error().contains("未提交设置保存请求"));
        assert_eq!(fixture.ui.get_snap_preference_save(), jchtools_ui::SnapPreferenceSave::Idle);
    }

    #[test]
    fn failed_model_retry_reenables_the_control_without_reconnecting() {
        let fixture = SnapFixture::new();
        let ui = &fixture.ui;
        ui.set_snap_connected(true);
        ui.set_snap_model("failed".into());
        ui.invoke_snap_retry_load();
        assert!(ui.get_snap_request_pending());
        assert_eq!(fixture.request(), json!({"command": "retry-load"}));

        fixture.apply(SnapMessage::Service(
            Ok(json!({"ok": false, "error": "模型文件损坏"})),
            SnapRequestKind::Requested,
        ));
        assert!(!ui.get_snap_request_pending());
        assert!(ui.get_snap_connected());
        assert_eq!(ui.get_snap_model(), "failed");
        assert_eq!(ui.get_snap_error(), "模型文件损坏");
        ui.invoke_snap_retry_load();
        assert!(ui.get_snap_request_pending());
        fixture.request();
    }

    #[test]
    fn records_modifier_order_named_keys_and_shifted_digits() {
        use slint::platform::Key;
        for (key, expected) in [
            (Key::F1, "Ctrl+F1"),
            (Key::LeftArrow, "Ctrl+Left"),
            (Key::Delete, "Ctrl+Delete"),
        ] {
            assert_eq!(
                recorded_hotkey(&char::from(key).to_string(), true, false, false, false).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            recorded_hotkey("&", true, true, true, true).as_deref(),
            Some("Ctrl+Alt+Shift+Win+7")
        );
        assert_eq!(
            recorded_hotkey("b", false, true, false, false).as_deref(),
            Some("Alt+B")
        );
        for (key, control) in [
            ("b", false),
            ("", true),
            ("文本", true),
            ("中", true),
            ("&", true),
        ] {
            assert_eq!(recorded_hotkey(key, control, false, false, false), None);
        }
    }

    #[test]
    fn initial_restore_blocks_readiness_and_installation_invalidates_an_inflight_check() {
        let mut generation = 0;
        assert_eq!(
            queue_snap_readiness(&mut AssetChecks::startup_pending(), &mut generation),
            None
        );
        let mut checks = AssetChecks::default();
        let first = queue_snap_readiness(&mut checks, &mut generation).unwrap();
        assert_eq!(queue_snap_readiness(&mut checks, &mut generation), None);
        assert_eq!(generation, first);
        let installing = supersede_snap_readiness(&mut checks, &mut generation);
        assert_ne!(first, installing);
        let fresh = queue_snap_readiness(&mut checks, &mut generation).unwrap();
        assert_ne!(fresh, installing);
    }

    #[test]
    fn cancelling_initialization_wins_even_if_assets_are_already_ready() {
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            snap_initialized(4, &cancel, Ok(())),
            SnapMessage::Initialized(4, Ok(()))
        ));
        assert!(
            matches!(snap_initialized(5, &cancel, Err("校验失败".into())),
            SnapMessage::Initialized(5, Err(reason)) if reason == "校验失败")
        );
        cancel.store(true, Ordering::Release);
        assert!(matches!(snap_initialized(6, &cancel, Ok(())),
            SnapMessage::Initialized(6, Err(reason)) if reason == "用户取消初始化"));
    }

    #[test]
    fn busy_connection_does_not_reopen_after_its_retry_window() {
        let started = Instant::now();
        let clock = Cell::new(started);
        let attempts = Cell::new(0);
        let result = connect_snap_pipe(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    clock.set(started + Duration::from_millis(1_995));
                    Err(io::Error::from_raw_os_error(231))
                } else {
                    Ok("late connection")
                }
            },
            || clock.get(),
            |delay| clock.set(clock.get() + delay),
        );

        assert_eq!(result.unwrap_err().raw_os_error(), Some(231));
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn copy_limit_round_trips_maximum_without_accepting_the_next_byte() {
        assert_eq!(parse_copy_kb(&format_copy_kb(usize::MAX)), Ok(usize::MAX));
        let whole = usize::MAX / 1000;
        let bytes = usize::MAX % 1000 + 1;
        let next = format!("{}.{:03}", whole + bytes / 1000, bytes % 1000);
        assert!(parse_copy_kb(&next).unwrap_err().contains("超出支持范围"));

        let decimal = format!("{}0", usize::MAX);
        assert!(parse_copy_kb(&decimal).unwrap_err().contains("超出支持范围"));
    }

    struct MemoryPipe<'a> {
        writes: &'a RefCell<Vec<u8>>,
        cancelled: &'a Cell<bool>,
        response: &'static [u8],
        fail_at: Option<&'static str>,
    }

    impl Write for MemoryPipe<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_at == Some("write") {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.writes.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_at == Some("flush") {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        }
    }

    impl SnapPipe for MemoryPipe<'_> {
        type Reader = Cursor<&'static [u8]>;

        fn server_pid(&self) -> u32 {
            48
        }

        fn clone_reader(&self) -> io::Result<Self::Reader> {
            if self.fail_at == Some("clone") {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(Cursor::new(self.response))
        }

        fn cancel_read(&self) {
            self.cancelled.set(true);
        }
    }

    #[test]
    fn pipe_retries_only_busy_within_the_connection_window() {
        let outcomes =
            RefCell::new([Err(io::Error::from_raw_os_error(231)), Ok("连接")].into_iter());
        let started = Instant::now();
        assert_eq!(
            connect_snap_pipe(
                || outcomes.borrow_mut().next().unwrap(),
                || started,
                |_| (),
            )
            .unwrap(),
            "连接"
        );
        let clock = Cell::new(started);
        let error = connect_snap_pipe(
            || {
                clock.set(started + Duration::from_secs(2));
                Err::<(), _>(io::Error::from_raw_os_error(231))
            },
            || clock.get(),
            |_| panic!("过期后不得继续等待"),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(231));
        let attempts = Cell::new(0);
        let error = connect_snap_pipe(
            || {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(io::Error::from_raw_os_error(5))
            },
            || started,
            |_| panic!("权限错误不得重试"),
        )
        .unwrap_err();
        assert_eq!(attempts.get(), 1);
        assert_eq!(error.raw_os_error(), Some(5));
    }

    #[test]
    fn pipe_does_not_send_to_unauthorized_peer_and_frames_only_one_request() {
        let writes = RefCell::new(Vec::new());
        let cancelled = Cell::new(false);
        let connect = || {
            Ok(MemoryPipe {
                writes: &writes,
                cancelled: &cancelled,
                response: b"{\"ok\":true}\nsecond line\n",
                fail_at: None,
            })
        };
        let request = serde_json::json!({ "command": "save-settings", "hotkey": "Ctrl+8", "autostart": false });
        let (result, _) = snap_pipe_exchange_with(
            "memory",
            &request,
            Duration::ZERO,
            connect,
            |pid| Err(format!("不属于当前安装：{pid}")),
            |reader, _| PipeRead::Finished(read_snap_line(reader)),
        );
        assert_eq!(result.unwrap_err(), "不属于当前安装：48");
        assert!(writes.borrow().is_empty());

        for request in [request, serde_json::json!({}), serde_json::json!([1, 2])] {
            writes.borrow_mut().clear();
            let (result, _) = snap_pipe_exchange_with(
                "memory",
                &request,
                Duration::ZERO,
                connect,
                |_| Ok(()),
                |reader, timeout| {
                    read_snap_pipe_with(reader, timeout, |thread, _| Some(thread.join().unwrap()))
                },
            );
            assert_eq!(result.unwrap(), serde_json::json!({"ok": true}));
            let written = writes.borrow();
            assert_eq!(written.last(), Some(&b'\n'));
            assert_eq!(written.iter().filter(|byte| **byte == b'\n').count(), 1);
            let mut sent: serde_json::Value = serde_json::from_slice(&written).unwrap();
            if let Some(fields) = sent.as_object_mut() {
                assert!(fields
                    .remove("diagnostic_id")
                    .unwrap()
                    .as_str()
                    .is_some_and(|id| !id.is_empty()));
            }
            assert_eq!(sent, request);
        }
        assert!(!cancelled.get());
    }

    #[test]
    fn pipe_distinguishes_missing_service_protocol_errors_and_timeout() {
        let writes = RefCell::new(Vec::new());
        let cancelled = Cell::new(false);
        let request = serde_json::json!({"command": "ping"});
        let (result, code) = snap_pipe_exchange_with::<MemoryPipe<'_>>(
            "memory",
            &request,
            Duration::ZERO,
            || Err(io::Error::from_raw_os_error(2)),
            |_| Ok(()),
            |reader, _| PipeRead::Finished(read_snap_line(reader)),
        );
        assert_eq!(code, Some(2));
        assert!(result.unwrap_err().contains("无法连接截图服务"));

        let request = serde_json::json!({"command": "get-state"});
        for (response, fail_at, expected) in [
            (b"".as_slice(), Some("write"), "发送服务请求失败"),
            (b"".as_slice(), Some("flush"), "刷新服务请求失败"),
            (b"".as_slice(), Some("clone"), "复制服务连接失败"),
            (b"\xff\n".as_slice(), None, "读取服务响应失败"),
            (b"".as_slice(), Some("spawn"), "启动响应读取线程失败"),
            (b"".as_slice(), None, "截图服务未返回响应"),
            (b"{incomplete\n".as_slice(), None, "截图服务响应格式错误"),
            (b"{}\n".as_slice(), Some("timeout"), "截图服务响应超时"),
        ] {
            let late_reader = RefCell::new(None);
            let (result, code) = snap_pipe_exchange_with(
                "memory",
                &request,
                Duration::ZERO,
                || {
                    Ok(MemoryPipe {
                        writes: &writes,
                        cancelled: &cancelled,
                        response,
                        fail_at,
                    })
                },
                |_| Ok(()),
                |reader, timeout| match fail_at {
                    Some("spawn") => PipeRead::NotStarted(io::ErrorKind::WouldBlock.into()),
                    _ => read_snap_pipe_with(reader, timeout, |thread, _| {
                        if fail_at == Some("timeout") {
                            late_reader.replace(Some(thread));
                            None
                        } else {
                            Some(thread.join().unwrap())
                        }
                    }),
                },
            );
            if let Some(thread) = late_reader.into_inner() {
                assert_eq!(thread.join().unwrap().unwrap(), "{}\n");
            }
            assert_eq!(code, None);
            assert!(result.unwrap_err().starts_with(expected), "{expected}");
            assert_eq!(cancelled.replace(false), fail_at == Some("timeout"));
        }
        let (ok, _) = snap_pipe_exchange_with(
            "memory",
            &request,
            Duration::ZERO,
            || {
                Ok(MemoryPipe {
                    writes: &writes,
                    cancelled: &cancelled,
                    response: b"{\"ok\":true,\"ready\":false}\n",
                    fail_at: None,
                })
            },
            |_| Ok(()),
            |reader, _| PipeRead::Finished(read_snap_line(reader)),
        );
        assert_eq!(ok.unwrap()["ready"], false);
    }

    #[cfg(windows)]
    #[test]
    fn update_sends_only_to_its_installation_and_retains_the_authorized_handle() {
        use std::os::windows::ffi::OsStrExt;

        let current = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let install = current.path().join("当前安装");
        std::fs::create_dir(&install).unwrap();
        let current_exe = install.canonicalize().unwrap().join("app.exe");
        let worker = install.join("JchTools.Background.exe");
        let other_worker = sibling.path().join("JchTools.Background.exe");
        std::fs::write(&worker, []).unwrap();
        std::fs::write(&other_worker, []).unwrap();

        let writes = RefCell::new(Vec::new());
        let cancelled = Cell::new(false);
        let opened = RefCell::new(std::rc::Weak::<u32>::new());
        let send_update = |can_open: bool, image: Option<&Path>, response: &'static [u8], connect_error| {
            writes.borrow_mut().clear();
            snap_update_request_with(
                "check-updates",
                |request, authorize| snap_pipe_exchange_with(
                    "memory",
                    request,
                    Duration::ZERO,
                    || match connect_error {
                        Some(code) => Err(io::Error::from_raw_os_error(code)),
                        None => Ok(MemoryPipe {
                            writes: &writes,
                            cancelled: &cancelled,
                            response,
                            fail_at: None,
                        }),
                    },
                    authorize,
                    |reader, _| PipeRead::Finished(read_snap_line(reader)),
                ),
                |pid| identify_snap_worker_with(
                    pid,
                    |pid| {
                        can_open.then(|| {
                            let handle = Rc::new(pid);
                            opened.replace(Rc::downgrade(&handle));
                            handle
                        })
                    },
                    |_, output, len| {
                        let Some(path) = image else { return false };
                        let mut wide = path.as_os_str().encode_wide();
                        let mut written = 0;
                        for (slot, unit) in output.iter_mut().zip(&mut wide) {
                            *slot = unit;
                            written += 1;
                        }
                        assert!(wide.next().is_none());
                        *len = written;
                        true
                    },
                ),
                || Ok(current_exe.clone()),
            )
        };

        let accepted: &[u8] = b"{\"ok\":true,\"update_operation_id\":\"update-1\"}\n";
        assert_eq!(send_update(false, None, accepted, Some(2)), Ok(None));
        assert_eq!(
            send_update(false, None, accepted, None),
            Err("无法确认截图后台身份".into())
        );
        assert!(writes.borrow().is_empty());
        assert_eq!(
            send_update(true, None, accepted, None),
            Err("无法读取截图后台映像，未发送更新请求".into())
        );
        assert!(opened.borrow().upgrade().is_none());
        assert!(writes.borrow().is_empty());
        assert_eq!(
            send_update(true, Some(&other_worker), accepted, None),
            Ok(None)
        );
        assert!(opened.borrow().upgrade().is_none());
        assert!(writes.borrow().is_empty());

        let rejected: &[u8] = "{\"ok\":false,\"error\":\"正在截图\"}\n".as_bytes();
        assert_eq!(
            send_update(true, Some(&worker), rejected, None),
            Err("正在截图".into())
        );
        assert!(opened.borrow().upgrade().is_none());
        let (peer, response) = send_update(true, Some(&worker), accepted, None).unwrap().unwrap();
        assert_eq!(response["update_operation_id"], "update-1");
        assert!(Rc::ptr_eq(&peer, &opened.borrow().upgrade().unwrap()));
        assert_eq!(*peer, 48);
        let request: serde_json::Value = serde_json::from_slice(&writes.borrow()).unwrap();
        assert_eq!(request["command"], "check-updates");
    }

    #[derive(Default)]
    struct DiagnosticEvents {
        spans: std::sync::atomic::AtomicU64,
        events: std::sync::Mutex<Vec<(tracing::Level, DiagnosticFields)>>,
    }

    #[derive(Default)]
    struct DiagnosticFields(std::collections::BTreeMap<&'static str, String>);

    impl tracing::field::Visit for DiagnosticFields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name(), value.into());
        }
    }

    #[derive(Clone, Default)]
    struct Diagnostics(Arc<DiagnosticEvents>);

    impl tracing::Subscriber for Diagnostics {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(self.0.spans.fetch_add(1, Ordering::Relaxed) + 1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = DiagnosticFields::default();
            event.record(&mut fields);
            self.0.events.lock().unwrap().push((*event.metadata().level(), fields));
        }
    }

    #[test]
    fn pipe_diagnostics_correlate_commands_without_logging_request_data() {
        use tracing::Level;

        let events = Diagnostics::default();
        let _subscriber = tracing::subscriber::set_default(events.clone());
        let writes = RefCell::new(Vec::new());
        let cancelled = Cell::new(false);
        for command in ["save-settings", "get-state"] {
            let (result, _) = snap_pipe_exchange_with(
                "memory",
                &serde_json::json!({"command": command, "hotkey": "Ctrl+Private"}),
                Duration::ZERO,
                || Ok(MemoryPipe {
                    writes: &writes,
                    cancelled: &cancelled,
                    response: b"",
                    fail_at: None,
                }),
                |_| Ok(()),
                |_, _| {
                    let written: serde_json::Value =
                        serde_json::from_slice(&writes.take()).unwrap();
                    let response = serde_json::json!({
                        "ok": true,
                        "diagnostic_id": written["diagnostic_id"],
                    });
                    PipeRead::Finished(Ok(response.to_string()))
                },
            );
            assert_eq!(result.unwrap()["ok"], true);
        }
        for command in ["ping", "capture"] {
            let (result, _) = snap_pipe_exchange_with::<MemoryPipe<'_>>(
                "memory",
                &serde_json::json!({"command": command}),
                Duration::ZERO,
                || Err(io::Error::from_raw_os_error(2)),
                |_| panic!("连接失败时不应授权"),
                |_, _| panic!("连接失败时不能读响应"),
            );
            assert!(result.is_err());
        }

        let recorded = events.0.events.lock().unwrap();
        let report = |level, event: &str, command: &str| {
            recorded.iter().find_map(|(actual_level, fields)| {
                (*actual_level == level
                    && fields.0.get("event").is_some_and(|value| value == event)
                    && fields.0.get("command").is_some_and(|value| value == command))
                    .then_some(&fields.0)
            }).unwrap_or_else(|| panic!("missing {level} {event} for {command}"))
        };
        for (command, level) in [("save-settings", Level::INFO), ("get-state", Level::DEBUG)] {
            report(level, "snap_control_request_started", command);
            let fields = report(level, "snap_control_request_completed", command);
            assert_eq!(fields["diagnostic_id_received"], "true");
        }
        assert_eq!(report(Level::DEBUG, "snap_service_pipe_pending", "ping")["stage"], "connect");
        let failure = report(Level::WARN, "snap_control_request_failed", "capture");
        assert_eq!(failure["stage"], "connect");
        assert_eq!(failure["request_written"], "false");
        assert!(recorded.iter().all(|(_, fields)| {
            fields.0.values().all(|value| !value.contains("Ctrl+Private"))
        }));
    }

    #[test]
    fn update_verifies_install_directory_not_just_worker_name() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let image = first.path().join("JchTools.Background.exe");
        let other = second.path().join("JchTools.Background.exe");
        let legacy = first.path().join("snap-ocr-worker.exe");
        std::fs::write(&image, "").unwrap();
        std::fs::write(&other, "").unwrap();
        std::fs::write(&legacy, "").unwrap();
        let locate = || Ok(first.path().canonicalize()?.join("app.exe"));
        assert_eq!(is_snap_worker_of_install(&image, locate), Ok(true));
        assert_eq!(is_snap_worker_of_install(&other, locate), Ok(false));
        assert_eq!(is_snap_worker_of_install(&legacy, locate), Ok(false));
        assert!(
            is_snap_worker_of_install(&first.path().join("missing.exe"), locate)
                .unwrap_err()
                .contains("无法核实截图后台路径")
        );
        assert!(
            is_snap_worker_of_install(&image, || Err(io::ErrorKind::PermissionDenied.into()))
                .unwrap_err()
                .contains("无法定位当前安装")
        );
    }

    #[test]
    fn update_proceeds_only_if_no_service_or_matching_service_accepts() {
        let refusal = || Err::<serde_json::Value, _>("拒绝发送更新".into());
        assert_eq!(
            snap_update_response(refusal(), Some(2), false, None::<()>),
            Ok(None)
        );
        assert_eq!(
            snap_update_response(refusal(), None, true, None::<()>),
            Ok(None)
        );
        assert_eq!(
            snap_update_response(refusal(), None, false, None::<()>).unwrap_err(),
            "拒绝发送更新"
        );
        assert_eq!(
            snap_update_response(Ok(serde_json::json!({"ok": true})), None, false, Some(48)),
            Ok(Some((48, serde_json::json!({"ok": true})))),
        );
        assert_eq!(
            snap_update_response(
                Ok(serde_json::json!({"ok": false, "error": "正在截图"})),
                None,
                false,
                Some(48)
            ),
            Err("正在截图".to_owned()),
        );
        assert_eq!(
            snap_update_response(Ok(serde_json::json!({"ok": false})), None, false, Some(48)),
            Err("截图后台没有接受此更新请求".to_owned()),
        );
    }
}
