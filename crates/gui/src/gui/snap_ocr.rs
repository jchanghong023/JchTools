//! 截图 OCR 页：就绪/初始化流程、命名管道请求与热键映射接线（自 gui.rs 拆分）。
use super::{
    ensure_snap_supervisor, snap_ocr_assets, snap_send_command, wake_event_loop, AppWindow, Arc,
    BufReader, ComponentHandle, Duration, Instant, Ordering, Rc, RefCell, Result, SnapCommand,
    SnapMessage, State,
};
use std::io::{BufRead, Write};

/// 已安装资产只在工作线程校验；打开工具页不会联网。
pub(super) fn start_snap_readiness(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    if ui.get_snap_initializing()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
    {
        return;
    }
    let (generation, sender, root) = {
        let mut state = state.borrow_mut();
        if state.asset_checks.restoring() || state.asset_checks.snap_pending {
            return;
        }
        state.asset_checks.snap_pending = true;
        state.snap_generation = state.snap_generation.wrapping_add(1);
        (
            state.snap_generation,
            state.snap_sender.clone(),
            state.asset_checks.root.clone(),
        )
    };
    ui.set_snap_ready(false);
    ui.set_snap_asset_status("正在离线校验已安装组件…".into());
    ui.set_snap_asset_detail("".into());
    ui.set_snap_error("".into());
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    jchtools_foundation::perf_span!("gui_snap_readiness_dispatch");
    std::thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        jchtools_foundation::perf_span!("gui_snap_readiness");
        let result = match root {
            Some(root) => snap_ocr_assets::readiness_at(&root),
            None => snap_ocr_assets::readiness(),
        };
        #[cfg(feature = "perf-tracing")]
        tracing::info!(
            target: "perf",
            event = "gui_snap_readiness_checked",
            generation,
            ok = result.is_ok(),
        );
        let _ = sender.send(SnapMessage::Readiness(generation, result));
        wake_event_loop();
    });
}

fn start_snap_initialize(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    if ui.get_snap_ready()
        || ui.get_snap_initializing()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
        || state.borrow().asset_checks.restoring()
    {
        return;
    }
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (generation, sender) = {
        let mut state = state.borrow_mut();
        state.snap_generation = state.snap_generation.wrapping_add(1);
        state.asset_checks.snap_pending = false;
        state.snap_init_cancel = Some(cancel.clone());
        (state.snap_generation, state.snap_sender.clone())
    };
    ui.set_snap_ready(false);
    ui.set_snap_initializing(true);
    ui.set_snap_error("".into());
    ui.set_snap_asset_detail("".into());
    ui.set_snap_progress("正在准备组件…".into());
    ui.set_snap_asset_status("正在初始化可选组件…".into());
    std::thread::spawn(move || {
        let result = snap_ocr_assets::initialize(&cancel, |progress| {
            let _ = sender.send(SnapMessage::Progress(generation, progress));
            wake_event_loop();
        });
        let result = if cancel.load(Ordering::Acquire) {
            Err("用户取消初始化".to_owned())
        } else {
            result
        };
        let _ = sender.send(SnapMessage::Initialized(generation, result));
        wake_event_loop();
    });
}

#[cfg(any(windows, test))]
pub(super) fn missing_snap_probe_pipe(command: &str, stage: &str, error_code: Option<i32>) -> bool {
    // 监督线程在复用服务前和等待启动时用 ping 探测，管道此时可能尚未创建。
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    command == "ping" && stage == "connect" && error_code == Some(ERROR_FILE_NOT_FOUND)
}

/// 每条请求打开独立管道连接；服务重启时无需保存失效句柄。
#[cfg(windows)]
pub(super) fn snap_pipe_request(request: &serde_json::Value) -> Result<serde_json::Value, String> {
    snap_pipe_request_on(
        &snap_ocr_assets::pipe_name()?,
        request,
        SNAP_PIPE_READ_TIMEOUT,
    )
}

/// 截图服务读响应的 deadline（C-1）：监督线程是全部管道命令的唯一串行执行者，
/// 服务挂起时一次永久阻塞会让界面按钮永久禁用且无恢复路径（O-11/O-30）。
/// 心跳/控制类命令正常都在毫秒级返回；10 秒已远超正常窗口，仅用于兜底挂起。
#[cfg(windows)]
const SNAP_PIPE_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// 在指定命名管道上执行一次「单连接请求-响应」（C-1：读响应带 deadline，
/// 服务挂起时按超时错误返回而不是永久阻塞）。生产用固定管道名与默认超时；
/// 回归测试经管道名与超时参数注入，用本地服务端模拟挂起。
#[cfg(windows)]
pub(super) fn snap_pipe_request_on(
    pipe: &str,
    request: &serde_json::Value,
    read_timeout: Duration,
) -> Result<serde_json::Value, String> {
    snap_pipe_exchange(pipe, request, read_timeout, |_| Ok(())).0
}

#[cfg(windows)]
fn snap_pipe_exchange(
    pipe: &str,
    request: &serde_json::Value,
    read_timeout: Duration,
    authorize: impl FnOnce(u32) -> Result<(), String>,
) -> (Result<serde_json::Value, String>, Option<i32>) {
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
                    | "save-copy-settings"
                    | "check-updates"
                    | "can-shutdown-for-update"
                    | "shutdown-for-update"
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
            connect_timeout_ms = 2000,
            read_timeout_ms = u64::try_from(read_timeout.as_millis()).unwrap_or(u64::MAX),
            "截图控制请求开始"
        );
    } else {
        tracing::info!(
            event = "snap_control_request_started",
            command,
            pipe,
            connect_timeout_ms = 2000,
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
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stream = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe)
            {
                Ok(stream) => break stream,
                // 服务只有一个管道实例。前一条响应写出后，它还需断开客户端并
                // 重新等待连接；立即发送下一条请求时应等待这个正常交接窗口。
                Err(error) if error.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    connect_error_code = error.raw_os_error();
                    io_error(&error);
                    return Err(format!("无法连接截图服务：{error}"));
                }
            }
        };
        use std::os::windows::io::AsRawHandle;
        // SAFETY: stream 是有效连接句柄，peer_pid 指针在同步查询期间有效。
        let _ = unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
                stream.as_raw_handle().cast(),
                &raw mut peer_pid,
            )
        };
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
        // 读响应放入独立线程、主线程限时 join（jchtools_file_core::process::join_with_deadline）：
        // 超时后取消原句柄上的未决读，让读线程以错误返回并退出（防线程泄漏）。
        let mut read_stream = stream
            .try_clone()
            .inspect_err(&mut io_error)
            .map_err(|error| format!("复制服务连接失败：{error}"))?;
        stage = "spawn_reader";
        let reader_span = tracing::Span::current();
        let reader = std::thread::Builder::new()
            .name("snap-pipe-read".into())
            .spawn(move || {
                let _entered = reader_span.enter();
                let mut response = String::new();
                BufReader::new(&mut read_stream)
                    .read_line(&mut response)
                    .map(|_| response)
            })
            .inspect_err(&mut io_error)
            .map_err(|error| format!("启动响应读取线程失败：{error}"))?;
        stage = "receive";
        let response = match jchtools_file_core::process::join_with_deadline(reader, read_timeout) {
            Some(Ok(response)) => response,
            Some(Err(error)) => {
                io_error(&error);
                return Err(format!("读取服务响应失败：{error}"));
            }
            None => {
                stage = "receive_timeout";
                cancel_pipe_io(&stream);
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

/// 更新命令不得发给占用会话管道的另一份安装。退出等待持有同一个真实进程句柄。
#[cfg(windows)]
pub(super) fn snap_update_request(
    command: &str,
) -> Result<Option<std::os::windows::io::OwnedHandle>, String> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut peer = None;
    let mut other_install = false;
    let (result, connect_error) = snap_pipe_exchange(
        &snap_ocr_assets::pipe_name()?,
        &serde_json::json!({"command": command}),
        SNAP_PIPE_READ_TIMEOUT,
        |pid| {
            // SAFETY: 仅查询映像及等待已连接的管道进程，不继承句柄，不请求终止权限。
            let process =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | 0x0010_0000, 0, pid) };
            if process.is_null() {
                return Err("无法确认截图后台身份".into());
            }
            // SAFETY: 独占 OpenProcess 返回的句柄，作用域结束时 CloseHandle。
            let process =
                unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(process.cast()) };
            let mut image = vec![0_u16; 32_768];
            let mut len = 32_768;
            // SAFETY: 句柄在调用期间有效，image 的容量与 len 一致。
            if unsafe {
                QueryFullProcessImageNameW(
                    process.as_raw_handle().cast(),
                    0,
                    image.as_mut_ptr(),
                    &raw mut len,
                )
            } == 0
            {
                return Err("无法读取截图后台映像，未发送更新请求".into());
            }
            let image =
                std::path::PathBuf::from(std::ffi::OsString::from_wide(&image[..len as usize]));
            let worker = std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .map_err(|error| format!("无法定位当前安装：{error}"))?
                .with_file_name("snap-ocr-worker.exe");
            let image = image
                .canonicalize()
                .map_err(|error| format!("无法核实截图后台路径：{error}"))?;
            if image != worker {
                other_install = true;
                return Err("截图后台不属于当前安装，未发送更新请求".into());
            }
            peer = Some(process);
            Ok(())
        },
    );
    if connect_error == Some(2) || other_install {
        return Ok(None);
    }
    let response = result?;
    if response["ok"] == true {
        Ok(peer)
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

#[cfg(not(windows))]
pub(super) fn snap_pipe_request(_request: &serde_json::Value) -> Result<serde_json::Value, String> {
    Err("截图服务仅支持 Windows".into())
}

/// 热键录制时 Shift+数字行/标点在 US 布局下的反向映射表（E-4）：带 Shift 的按键
/// 事件文本是布局映射后的符号（如 Shift+7 → "&"），录制必须还原回基础键。
/// 本表必须与 optional/snap-ocr-worker 侧录制逻辑的同一映射逐对保持一致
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

pub(super) fn wire_snap_ocr(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let weak = ui.as_weak();
    let state_init = state.clone();
    ui.on_snap_initialize(move || {
        if let Some(ui) = weak.upgrade() {
            if state_init.borrow().asset_checks.restoring() {
                state_init.borrow_mut().asset_checks.snap_action_pending = true;
                ui.set_snap_asset_status("正在恢复设置，完成后检查组件…".into());
            } else if ui.get_snap_ready() {
                start_snap_readiness(&ui, &state_init);
            } else {
                start_snap_initialize(&ui, &state_init);
            }
        }
    });
    let weak = ui.as_weak();
    let state_cancel = state.clone();
    ui.on_snap_cancel_initialize(move || {
        if let Some(cancel) = &state_cancel.borrow().snap_init_cancel {
            cancel.store(true, Ordering::Release);
        }
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_asset_status("正在取消初始化…".into());
        }
    });
    let weak = ui.as_weak();
    let state_connect = state.clone();
    ui.on_snap_connect(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_request_pending(true);
            if state_connect.borrow().asset_checks.migration_pending() {
                ui.set_snap_service_status("等待运行目录迁移结束后连接截图服务…".into());
                return;
            }
            ui.set_snap_service_status("正在连接截图服务…".into());
            ensure_snap_supervisor(&state_connect);
        }
    });
    let weak = ui.as_weak();
    ui.on_snap_record_key(move |key, control, alt, shift, meta| {
        let Some(ui) = weak.upgrade() else { return };
        if !(control || alt || shift || meta) {
            return;
        }
        let Some(code) = normalize_recorded_primary_key(&key, shift) else {
            return;
        };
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
            // number ∈ 1..=24：直接按十进制拼出 F1–F24。
            let number = number + 1;
            combination.push('F');
            combination.push_str(&number.to_string());
        } else if let Some(name) = snap_named_hotkey(code) {
            combination.push_str(name);
        } else {
            return;
        }
        if ui.get_snap_copy_recording() {
            ui.set_snap_copy_hotkey_draft(combination.into());
            ui.set_snap_copy_recording(false);
            ui.set_snap_copy_settings_error("".into());
        } else {
            ui.set_snap_hotkey_draft(combination.into());
            ui.set_snap_recording(false);
        }
        ui.set_snap_error("".into());
    });
    let weak = ui.as_weak();
    let state_save = state.clone();
    ui.on_snap_save_settings(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_request_pending(true);
            snap_send_command(
                &state_save,
                SnapCommand::Request(serde_json::json!({
                    "command": "save-settings",
                    "hotkey": if ui.get_screen() == 7 { ui.get_snap_hotkey() } else { ui.get_snap_hotkey_draft() }.as_str(),
                    "autostart": if ui.get_screen() == 6 { ui.get_snap_autostart() } else { ui.get_snap_autostart_draft() },
                })),
            );
        }
    });
    let weak = ui.as_weak();
    let state_copy_save = state.clone();
    ui.on_snap_save_copy_settings(move || {
        let Some(ui) = weak.upgrade() else { return };
        let max_image_bytes = match parse_copy_kb(ui.get_snap_max_image_kb_draft().as_str()) {
            Ok(bytes) => bytes,
            Err(error) => {
                ui.set_snap_copy_settings_error(error.into());
                return;
            }
        };
        ui.set_snap_copy_settings_error("".into());
        ui.set_snap_copy_saving(true);
        ui.set_snap_copy_confirming(false);
        ui.set_snap_request_pending(true);
        snap_send_command(
            &state_copy_save,
            SnapCommand::Request(serde_json::json!({
                "command": "save-copy-settings",
                "copy_hotkey": ui.get_snap_copy_hotkey_draft().as_str(),
                "max_image_bytes": max_image_bytes,
            })),
        );
    });
    let weak = ui.as_weak();
    ui.on_snap_draft_autostart(move |enabled| {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_autostart_draft(enabled);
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
