//! 前台与统一后台的交接：实例归属、常驻启动和登录设置。
use super::{AppWindow, ComponentHandle, Rc, RefCell, State};
#[cfg(windows)]
use jchtools_foundation::{
    app_exit::{self, ControlEndpoint, ControlListener},
    background_runtime,
};
use serde_json::{json, Value};
#[cfg(any(windows, test))]
use std::{path::PathBuf, time::Duration};
#[cfg(windows)]
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::Instant,
};

#[cfg(windows)]
pub(super) fn claim_foreground() -> anyhow::Result<Option<Option<ControlListener>>> {
    if cfg!(test) {
        return Ok(Some(None));
    }
    claim_or_forward(
        || {
            if app_exit::exiting()? {
                return Ok(true);
            }
            if let Err(error) = app_exit::maintenance::require_install_ready() {
                tracing::warn!(event = "gui_launch_skipped", stage = "install_readiness",
                    reason = %jchtools_foundation::logging::safe_error(&error));
                return Ok(true);
            }
            Ok(false)
        },
        || ControlEndpoint::Foreground.claim(),
        || super::run::activation_message(std::env::args_os().skip(1)),
        forward_foreground,
    )
    .map(|listener| listener.map(Some))
    .map_err(anyhow::Error::msg)
}

#[cfg(windows)]
fn claim_or_forward<T>(
    mut denied: impl FnMut() -> Result<bool, String>,
    mut claim: impl FnMut() -> Result<Option<T>, String>,
    activation: impl FnOnce() -> Option<String>,
    forward: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<Option<T>, String> {
    if denied()? {
        return Ok(None);
    }
    if let Some(listener) = claim()? {
        return Ok(Some(listener));
    }
    let Some(message) = activation() else {
        return Ok(None);
    };
    match forward(&message) {
        Ok(true) => Ok(None),
        Ok(false) if !message.starts_with("update:") => {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !denied()? {
                if let Some(listener) = claim()? {
                    return Ok(Some(listener));
                }
                if Instant::now() >= deadline {
                    return Err("主窗口暂时没有响应，请稍后重试".into());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(None)
        }
        Ok(false) => Ok(None),
        Err(error) if message.starts_with("update:") => {
            tracing::warn!(event = "update_notification_not_forwarded",
                reason = %jchtools_foundation::logging::safe_error(&error));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn forward_foreground(message: &str) -> Result<bool, String> {
    use background_runtime::{FOREGROUND_CLOSED, FOREGROUND_STATUS_REQUEST};
    let endpoint = ControlEndpoint::Foreground;
    let timeout = Duration::from_secs(1);
    match endpoint.request_if_present(message, timeout) {
        Ok(Some(reply)) => Ok(reply != FOREGROUND_CLOSED),
        Ok(None) => Ok(false),
        Err(error) => match endpoint.request_if_present(FOREGROUND_STATUS_REQUEST, timeout) {
            Ok(None) => Ok(false),
            Ok(Some(reply)) if reply == FOREGROUND_CLOSED => Ok(false),
            _ => Err(error),
        },
    }
}

pub(super) fn wire_login(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let weak = ui.as_weak();
    ui.on_snap_draft_autostart(move |enabled| {
        if let Some(ui) = weak.upgrade() {
            ui.set_snap_autostart_draft(enabled);
        }
    });
    let weak = ui.as_weak();
    let state = Rc::clone(state);
    ui.on_background_save_login(move || {
        if let Some(ui) = weak.upgrade() {
            // 与其他后台设置共用串行请求和实际生效值回执，不启动宿主或检查模型。
            super::snap_ocr::submit_preference_save(
                &ui,
                &state,
                super::snap_ocr::SnapPreferenceChange::Login(ui.get_snap_autostart_draft()),
            );
        }
    });
}

pub(super) fn login_request(enabled: bool) -> Value {
    json!({"command": "save-autostart", "autostart": enabled})
}

/// 截图和登录设置共用已核实归属的 JSON 控制通道。
#[cfg(windows)]
fn exchange(request: &Value) -> Result<super::snap_ocr::PipeResult, String> {
    Ok(super::snap_ocr::snap_pipe_exchange(
        &super::snap_ocr_assets::pipe_name()?,
        request,
        super::snap_ocr::SNAP_PIPE_READ_TIMEOUT,
        |pid| {
            if ControlEndpoint::Background.owns_pid(pid) {
                Ok(())
            } else {
                Err(
                    "无法确认当前安装与会话的后台；若旧版仍在运行，请先退出旧版或完成安装维护"
                        .into(),
                )
            }
        },
    ))
}

pub(super) fn request(command: &Value) -> Result<Value, String> {
    #[cfg(windows)]
    return exchange(command)?.0;
    #[cfg(not(windows))]
    {
        let _ = command;
        Err("应用后台仅支持 Windows".into())
    }
}

pub(super) fn request_screenshot_probe(command: &Value) -> Result<Option<Value>, String> {
    #[cfg(windows)]
    {
        let (reply, connect_error) = exchange(command)?;
        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        if connect_error == Some(ERROR_FILE_NOT_FOUND.cast_signed()) {
            return Ok(None);
        }
        reply.map(Some)
    }
    #[cfg(not(windows))]
    request(command).map(Some)
}

#[cfg(windows)]
pub(super) fn start_resident() -> Result<(), String> {
    activate(background_runtime::RESIDENT_REQUEST)
}

#[cfg(windows)]
pub(super) fn activate_foreground() -> Result<(), String> {
    activate(background_runtime::ACTIVATE_REQUEST)
}

#[cfg(windows)]
fn resume_and_activate() -> Result<(), String> {
    jchtools_xberg::xberg_runtime::resume_background()?;
    activate_foreground()
}

#[cfg(windows)]
fn activate(command: &str) -> Result<(), String> {
    // 首帧、重连和凭据维护可并发到达；相同前台只保留一个启动中的子进程。
    static STARTING: Mutex<Option<std::process::Child>> = Mutex::new(None);
    let mut starting = STARTING.lock().map_err(|_| "后台启动状态不可读")?;
    allowed_to_start()?;
    let endpoint = ControlEndpoint::Background;
    let result = activate_with(
        || endpoint.request_if_present_waiting_for_retirement(command, Duration::from_secs(3)),
        legacy_endpoint_present,
        || {
            if let Some(child) = starting.as_mut() {
                if child
                    .try_wait()
                    .map_err(|error| format!("后台进程状态不可读：{error}"))?
                    .is_none()
                {
                    return Ok(());
                }
            }
            *starting = Some(launch_worker(
                allowed_to_start,
                super::snap_ocr_assets::worker_install_path,
                jchtools_file_core::process::run_with_timeout,
                std::env::current_exe,
                |worker| worker.spawn(),
            )?);
            Ok(())
        },
        || endpoint.activate(command).map(drop),
    );
    if result.is_ok() {
        *starting = None;
    } else if let Some(child) = starting.as_mut() {
        if let Ok(status) = child.try_wait() {
            if let Some(error) = worker_exit_error(status, &mut child.stderr) {
                *starting = None;
                return Err(error);
            }
        }
    }
    result
}

#[cfg(windows)]
fn allowed_to_start() -> Result<(), String> {
    if app_exit::exiting()? {
        return Err("正在退出或维护，暂不启动后台".into());
    }
    jchtools_xberg::xberg_runtime::background_allowed()
}

#[cfg(windows)]
fn legacy_endpoint_present() -> Result<bool, String> {
    use windows_sys::Win32::{Foundation::*, System::Pipes::WaitNamedPipeW};
    let name: Vec<u16> = super::snap_ocr_assets::pipe_name()?
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: name 在调用期间是有效且以 NUL 结束的 UTF-16。只观察是否存在，不向旧端点发请求。
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error().map(i32::cast_unsigned) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        Some(ERROR_SEM_TIMEOUT | ERROR_PIPE_BUSY) => Ok(true),
        _ => Err(format!("无法核实现有后台：{error}")),
    }
}

#[cfg(any(windows, test))]
fn activate_with(
    mut existing: impl FnMut() -> Result<Option<String>, String>,
    legacy_present: impl FnOnce() -> Result<bool, String>,
    launch: impl FnOnce() -> Result<(), String>,
    activate: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if existing()?.is_some() {
        return Ok(());
    }
    if legacy_present()? {
        if existing()?.is_some() {
            return Ok(());
        }
        return Err("现有后台尚未确认支持统一控制，请退出旧版或完成安装维护".into());
    }
    launch()?;
    activate()
}

#[cfg(any(windows, test))]
fn validate_capabilities(
    output: &jchtools_file_core::process::CapturedOutput,
    request_id: impl std::fmt::Display,
) -> Result<(), String> {
    let capabilities: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    tracing::info!(component = "snap_supervisor", event = "snap_capabilities_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, exit_code = ?output.status.code(), stdout_bytes = output.stdout.len(), stdout_truncated = output.stdout_truncated, shared_xberg_protocol = ?capabilities["shared_xberg_protocol"].as_u64(), background_service_protocol = ?capabilities["background_service_protocol"].as_u64(), "后台能力检查完成");
    if !output.status.success()
        || output.stdout_truncated
        || !jchtools_foundation::app_identity::background_supports(&capabilities)
    {
        tracing::error!(component = "snap_supervisor", event = "snap_capabilities_rejected", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "validation", "后台能力不兼容");
        return Err("随包后台协议不兼容，请修复安装；不会启动旧版独占引擎".into());
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn launch_worker<C: SpawnedWorker>(
    allowed: impl Fn() -> Result<(), String>,
    locate_worker: impl FnOnce() -> Result<PathBuf, String>,
    probe: impl FnOnce(
        &mut std::process::Command,
        Duration,
    ) -> anyhow::Result<jchtools_file_core::process::CapturedOutput>,
    locate_main: impl FnOnce() -> std::io::Result<PathBuf>,
    spawn: impl FnOnce(&mut std::process::Command) -> std::io::Result<C>,
) -> Result<C, String> {
    allowed()?;
    let executable = locate_worker()?;
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "snap_supervisor", event = "snap_capabilities_request", operation_id = %request_id, request_id = %request_id, attempt = 1, executable = %executable.display(), arguments = "--capabilities", timeout_ms = 10000, "检查后台能力");
    let mut command = std::process::Command::new(&executable);
    command.arg("--capabilities");
    let output = probe(&mut command, Duration::from_secs(10)).map_err(|error| {
        tracing::error!(component = "snap_supervisor", event = "snap_capabilities_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "execute", "后台能力检查失败");
        format!("工具箱后台能力检查失败：{error}")
    })?;
    validate_capabilities(&output, &request_id)?;
    // 能力探测期间可能收到托盘退出或升级请求。
    allowed()?;
    let main_exe = locate_main().map_err(|error| format!("无法定位主程序：{error}"))?;
    tracing::info!(component = "snap_supervisor", event = "snap_service_spawn_started", operation_id = %request_id, request_id = %request_id, attempt = 1, executable = %executable.display(), main_exe = %main_exe.display(), arguments = "--service --main-exe", "启动后台");
    let mut command = std::process::Command::new(&executable);
    command
        .arg("--service")
        .arg("--main-exe")
        .arg(main_exe)
        .stderr(std::process::Stdio::piped());
    let child = spawn(&mut command).map_err(|error| {
        tracing::error!(component = "snap_supervisor", event = "snap_service_spawn_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "spawn", error_type = ?error.kind(), error_code = ?error.raw_os_error(), "后台进程启动失败");
        format!("无法启动后台：{error}")
    })?;
    tracing::info!(component = "snap_supervisor", event = "snap_service_spawn_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, peer_pid = child.pid(), "后台进程已创建，等待控制通道");
    Ok(child)
}

#[cfg(any(windows, test))]
trait SpawnedWorker {
    fn pid(&self) -> u32;
}

#[cfg(windows)]
impl SpawnedWorker for std::process::Child {
    fn pid(&self) -> u32 {
        self.id()
    }
}

#[cfg(any(windows, test))]
fn worker_exit_error(
    status: Option<std::process::ExitStatus>,
    stderr: &mut Option<impl std::io::Read>,
) -> Option<String> {
    let status = status?;
    tracing::error!(
        component = "snap_supervisor",
        event = "snap_service_start_failed",
        stage = "early_exit",
        exit_code = status.code(),
        "后台在控制通道就绪前退出"
    );
    let mut message = String::new();
    if let Some(mut stderr) = stderr.take() {
        let _ = stderr.read_to_string(&mut message);
    }
    let detail = message.trim();
    Some(if detail.is_empty() {
        format!("后台启动失败（退出码：{status}）")
    } else {
        format!("后台启动失败：{detail}")
    })
}

#[cfg(windows)]
#[derive(PartialEq, Eq)]
enum FrameActivation {
    Pending,
    Requested,
    Shown,
}

#[cfg(windows)]
impl FrameActivation {
    fn request(&mut self) -> bool {
        if *self == Self::Shown {
            return true;
        }
        *self = Self::Requested;
        false
    }

    fn show(&mut self, normal: bool) -> bool {
        std::mem::replace(self, Self::Shown) == Self::Requested || normal
    }
}

#[cfg(windows)]
type HandoffResult = Result<(), String>;

#[cfg(windows)]
#[derive(Clone)]
pub(super) struct ForegroundBackground {
    frame: Arc<Mutex<FrameActivation>>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
    handoff: Arc<Mutex<Option<HandoffResult>>>,
    on_activation: Arc<dyn Fn(HandoffResult) + Send + Sync>,
}

#[cfg(windows)]
impl ForegroundBackground {
    pub(super) fn new(on_activation: impl Fn(Result<(), String>) + Send + Sync + 'static) -> Self {
        Self {
            frame: Arc::new(Mutex::new(FrameActivation::Pending)),
            worker: Arc::default(),
            handoff: Arc::default(),
            on_activation: Arc::new(on_activation),
        }
    }

    pub(super) fn first_frame(&self, normal: bool) -> bool {
        let activate = self.frame.lock().is_ok_and(|mut frame| frame.show(normal));
        if activate {
            self.start(resume_and_activate);
        }
        activate
    }

    pub(super) fn normal_open(&self) {
        if self.frame.lock().is_ok_and(|mut frame| frame.request()) {
            self.start(resume_and_activate);
        }
    }

    fn start(&self, activate: impl FnOnce() -> HandoffResult + Send + 'static) {
        let Ok(mut worker) = self.worker.lock() else {
            return;
        };
        if worker.as_ref().is_some_and(|worker| !worker.is_finished()) {
            return;
        }
        let handoff = self.handoff.clone();
        let on_activation = self.on_activation.clone();
        let spawned = std::thread::Builder::new().name("background-activation".into())
            .spawn(move || {
                let result = activate().inspect_err(|error| {
                    tracing::warn!(reason = %jchtools_foundation::logging::safe_error(error), "正常前台激活未完成");
                });
                if let Ok(mut handoff) = handoff.lock() {
                    *handoff = Some(result.clone());
                }
                on_activation(result);
            });
        match spawned {
            Ok(thread) => *worker = Some(thread),
            Err(error) => {
                tracing::warn!(%error, "无法向统一后台提交前台激活");
                if let Ok(mut handoff) = self.handoff.lock() {
                    *handoff = Some(Err(error.to_string()));
                }
            }
        }
    }

    pub(super) fn finish(&self) {
        let worker = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    pub(super) fn wait_for_migration(
        &self,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        let mut last_progress = None;
        while !cancel.load(Ordering::Acquire) {
            let activated = self
                .handoff
                .lock()
                .map_err(|_| "后台交接状态不可读")?
                .clone();
            if let Some(result) = activated {
                result?;
                let reply = ControlEndpoint::Background.request_with_timeout(
                    background_runtime::RUNTIME_MIGRATION_REQUEST,
                    Duration::from_secs(3),
                )?;
                let status: background_runtime::RuntimeMigration =
                    serde_json::from_str(&reply).map_err(|_| "后台迁移状态不可读")?;
                if let Some(message) = status
                    .progress
                    .filter(|message| last_progress.as_ref() != Some(message))
                {
                    progress(message.clone());
                    last_progress = Some(message);
                }
                if status.finished {
                    return status.error.map_or(Ok(()), Err);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("窗口已停止读取迁移状态".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn login_save_uses_only_the_login_draft_without_starting_or_waiting_for_ocr() {
        let ui = super::super::model_fixture::model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let (commands, receiver) = std::sync::mpsc::channel();
        state.borrow_mut().snap_commands = Some(commands);
        wire_login(&ui, &state);
        ui.set_active_page(super::super::PageKey::SnapOcr);
        ui.set_snap_hotkey_draft("Ctrl+P".into());
        assert!(!ui.get_snap_ready());
        ui.invoke_snap_draft_autostart(true);
        assert!(!ui.get_snap_autostart());
        ui.invoke_background_save_login();
        assert!(ui.get_snap_request_pending());
        let command = receiver.try_recv().unwrap();
        let (result, kind) = super::super::run_snap_command(
            command,
            || panic!("保存登录设置不可拉起后台"),
            |request| match (request["command"].as_str(), request["autostart"].as_bool()) {
                (Some("save-autostart"), Some(true)) if request.get("hotkey").is_none() => {
                    Ok(json!({"ok": true, "autostart": true}))
                }
                _ => Err("未发送独立的登录设置保存请求".into()),
            },
            || Ok(()),
        );
        assert_eq!(kind, super::super::SnapRequestKind::LoginSave);
        assert_eq!(result.as_ref().unwrap()["autostart"], true);
        assert!(receiver.try_recv().is_err());

        let (out, input) = super::super::control::event_channel();
        let pump =
            super::super::UiPump::new(input, state.clone(), super::super::EventSender::new(out));
        let apply = |result, kind| {
            state
                .borrow()
                .snap_sender
                .send(super::super::SnapMessage::Service(result, kind))
                .unwrap();
            pump.apply_snap_messages(&ui);
        };
        apply(
            Ok(json!({"ok": true, "autostart": false})),
            super::super::SnapRequestKind::Requested,
        );
        assert!(ui.get_snap_request_pending());
        assert!(!ui.get_snap_autostart());
        apply(result, kind);
        assert!(!ui.get_snap_request_pending());
        assert!(ui.get_snap_autostart());
    }

    #[cfg(windows)]
    #[test]
    fn forwarded_normal_open_waits_for_the_first_frame_even_on_an_about_start() {
        let mut ordinary = FrameActivation::Pending;
        assert!(!ordinary.request());
        assert!(!ordinary.request());
        assert!(ordinary.show(false));
        assert!(ordinary.request());

        let mut notification = FrameActivation::Pending;
        assert!(!notification.show(false));
        assert!(notification.request());
    }

    #[cfg(windows)]
    #[test]
    fn startup_handoff_finishes_before_process_can_exit_after_closing_the_window() {
        let (reply, observed) = std::sync::mpsc::channel();
        let background = ForegroundBackground::new(move |result| reply.send(result).unwrap());
        background.start(|| Ok(()));
        background.finish();
        assert_eq!(observed.try_recv(), Ok(Ok(())));
    }

    #[cfg(windows)]
    #[test]
    fn existing_instance_or_shutdown_prevents_opening_a_second_window() {
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(None::<()>),
                || Some("settings".into()),
                |message| {
                    if message == "settings" {
                        Err("原窗口无法显示".into())
                    } else {
                        Ok(true)
                    }
                },
            ),
            Err("原窗口无法显示".into()),
        );
        let first = Cell::new(true);
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(if first.replace(false) { None } else { Some(()) }),
                || Some("open".into()),
                |_| Ok(false),
            ),
            Ok(Some(())),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(None::<()>),
                || Some("update:notice".into()),
                |_| Err("更新通知已失效".into()),
            ),
            Ok(None),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(None::<()>),
                || None,
                |_| panic!("不转发残缺通知"),
            ),
            Ok(None),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(true),
                || -> Result<Option<()>, String> { panic!("退出中不能重新声明") },
                || panic!("退出中不解析唤起"),
                |_| panic!("退出中不转发"),
            ),
            Ok(None),
        );
        assert_eq!(
            claim_or_forward(
                || Ok(false),
                || Ok(Some(())),
                || panic!("首次启动不需要转发"),
                |_| panic!("首次启动不需要转发"),
            ),
            Ok(Some(())),
        );
    }

    #[test]
    fn only_absent_endpoints_authorize_launch_and_incompatible_hosts_are_not_replaced() {
        let no_probe = || panic!("共享控制已给出结果，不查看旧端点");
        let no_launch = || panic!("未经证实后台缺席，不能启动");
        assert!(activate_with(|| Ok(Some(String::new())), no_probe, no_launch, no_launch).is_ok());
        assert_eq!(
            activate_with(
                || Err("旧后台或连接忙".into()),
                no_probe,
                no_launch,
                no_launch
            ),
            Err("旧后台或连接忙".into()),
        );
        assert_eq!(
            activate_with(
                || Ok(None),
                || Err("无法核实旧管道".into()),
                no_launch,
                no_launch
            ),
            Err("无法核实旧管道".into()),
        );
        assert!(
            activate_with(|| Ok(None), || Ok(true), no_launch, no_launch)
                .unwrap_err()
                .contains("现有后台")
        );
        let control_appeared = Cell::new(false);
        assert!(activate_with(
            || Ok(control_appeared.replace(true).then(String::new)),
            || Ok(true),
            no_launch,
            no_launch,
        )
        .is_ok());
        let launched = Cell::new(false);
        assert!(activate_with(
            || Ok(None),
            || Ok(false),
            || {
                launched.set(true);
                Ok(())
            },
            || {
                assert!(launched.get());
                Ok(())
            },
        )
        .is_ok());
    }

    struct WorkerPid(u32);

    impl SpawnedWorker for WorkerPid {
        fn pid(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn worker_launch_rechecks_shutdown_after_the_capabilities_probe() {
        let gate_open = Cell::new(true);
        let result = launch_worker(
            || {
                if gate_open.get() {
                    Ok(())
                } else {
                    Err("退出已开始".into())
                }
            },
            || Ok("fake-worker.exe".into()),
            |_, _| {
                gate_open.set(false);
                Ok(valid_capabilities())
            },
            || panic!("退出开始后不再定位程序"),
            |_| -> std::io::Result<WorkerPid> { panic!("退出开始后不能启动进程") },
        );
        assert!(matches!(&result, Err(error) if error == "退出已开始"));
    }

    fn valid_capabilities() -> jchtools_file_core::process::CapturedOutput {
        jchtools_file_core::process::CapturedOutput {
            status: exit_status(0),
            stdout: br#"{"shared_xberg_protocol":3,"background_service_protocol":2}"#.to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    #[test]
    fn worker_launch_handles_probe_spawn_and_path_failures_distinctly() {
        let located = || Ok("fake-worker.exe".into());
        let main = || Ok("test dir/JchTools.exe".into());
        let probe = |_: &mut std::process::Command, _: Duration| Ok(valid_capabilities());
        let bad_probe = launch_worker(
            || Ok(()),
            located,
            |_, _| anyhow::bail!("进程超时"),
            main,
            |_| -> std::io::Result<WorkerPid> { panic!("能力未通过不能启动") },
        );
        assert!(matches!(bad_probe, Err(error) if error == "工具箱后台能力检查失败：进程超时"));
        let bad_path = launch_worker(
            || Ok(()),
            located,
            probe,
            || Err(std::io::Error::other("程序路径失效")),
            |_| -> std::io::Result<WorkerPid> { panic!("主程序无法定位") },
        );
        assert!(matches!(bad_path, Err(error) if error == "无法定位主程序：程序路径失效"));
        let bad_spawn = launch_worker(
            || Ok(()),
            located,
            probe,
            main,
            |_| Err::<WorkerPid, _>(std::io::Error::other("系统拒绝")),
        );
        assert!(matches!(bad_spawn, Err(error) if error == "无法启动后台：系统拒绝"));
        let started = launch_worker(
            || Ok(()),
            located,
            probe,
            main,
            |cmd| {
                let args = cmd.get_args().collect::<Vec<_>>();
                assert_eq!(
                    args,
                    ["--service", "--main-exe", "test dir/JchTools.exe"].map(std::ffi::OsStr::new),
                );
                Ok(WorkerPid(21))
            },
        );
        assert!(matches!(started, Ok(WorkerPid(21))));
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn refuses_invalid_truncated_or_failed_worker_capability_probes() {
        let valid = r#"{"shared_xberg_protocol":3,"background_service_protocol":2}"#;
        for (code, truncated, stdout, compatible) in [
            (0, false, valid, true),
            (1, false, valid, false),
            (0, true, valid, false),
            (0, false, "{", false),
            (0, false, r#"{"shared_xberg_protocol":3}"#, false),
            (
                0,
                false,
                r#"{"shared_xberg_protocol":2,"background_service_protocol":2}"#,
                false,
            ),
            (
                0,
                false,
                r#"{"shared_xberg_protocol":3,"background_service_protocol":1}"#,
                false,
            ),
        ] {
            let mut output = valid_capabilities();
            output.status = exit_status(code);
            output.stdout_truncated = truncated;
            output.stdout = stdout.as_bytes().to_vec();
            match validate_capabilities(&output, "test") {
                Ok(()) => assert!(compatible),
                Err(error) => assert!(!compatible && error.contains("不会启动旧版独占引擎")),
            }
        }
    }

    #[test]
    fn worker_exit_output_is_consumed_only_after_exit_and_reported_as_a_startup_error() {
        let mut stderr = Some(std::io::Cursor::new("  无法访问设置目录\n".as_bytes()));
        assert!(
            worker_exit_error(None, &mut stderr).is_none(),
            "运行中不能阻塞读取输出"
        );
        assert_eq!(
            worker_exit_error(Some(exit_status(2)), &mut stderr).as_deref(),
            Some("后台启动失败：无法访问设置目录"),
        );
        assert!(stderr.is_none());
        let mut stderr = Some(std::io::Cursor::new([0xff, 0xff]));
        assert!(worker_exit_error(Some(exit_status(2)), &mut stderr)
            .unwrap()
            .contains("退出码"));
    }
}
