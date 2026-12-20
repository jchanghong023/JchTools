use super::client::{connect, exchange, log_response, pipe_server_pid};
use super::{ProcessIdToSessionId, QUERY_TIMEOUT};
use jchtools_foundation::logging;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

pub(super) fn identity() -> Result<String, String> {
    identity_on(jchtools_foundation::app_paths::state_dir, current_session)
}

pub(super) fn identity_for(root: &Path) -> Result<String, String> {
    identity_in(root, current_session)
}

fn identity_on(
    root: impl FnOnce() -> Result<PathBuf, String>,
    session: impl FnOnce() -> Option<u32>,
) -> Result<String, String> {
    identity_in(&root()?, session)
}

fn current_session() -> Option<u32> {
    let mut session = 0;
    // SAFETY: 当前进程 ID 与有效可写 session 指针。
    let pid = unsafe { GetCurrentProcessId() };
    // SAFETY: session 指针有效，pid 为当前进程。
    let ok = unsafe { ProcessIdToSessionId(pid, &raw mut session) };
    (ok != 0).then_some(session)
}

fn identity_in(root: &Path, session: impl FnOnce() -> Option<u32>) -> Result<String, String> {
    let session = session().ok_or("无法查询 Windows 登录会话")?;
    let digest = Sha256::digest(format!("{}:{session}", root.display()).as_bytes());
    Ok(hex::encode(digest))
}

pub(super) fn pipe_name() -> Result<String, String> {
    pipe_name_on(jchtools_foundation::app_paths::state_dir, current_session)
}

fn pipe_name_on(
    root: impl FnOnce() -> Result<PathBuf, String>,
    session: impl FnOnce() -> Option<u32>,
) -> Result<String, String> {
    Ok(pipe_for(&identity_on(root, session)?))
}

pub(super) fn pipe_for(id: &str) -> String {
    format!(r"\\.\pipe\jchtools-xberg-{id}")
}

fn background_gate(resume: bool) -> Result<(), String> {
    background_gate_on(resume, jchtools_foundation::app_paths::state_dir, current_session)
}

fn background_gate_on(
    resume: bool,
    root: impl FnOnce() -> Result<PathBuf, String>,
    session: impl FnOnce() -> Option<u32>,
) -> Result<(), String> {
    gate_in(resume, root, |path| identity_in(path, session))
}

fn gate_in(
    resume: bool,
    root: impl FnOnce() -> Result<PathBuf, String>,
    identity: impl FnOnce(&Path) -> Result<String, String>,
) -> Result<(), String> {
    let marker = marker_from(root, identity)?;
    if resume {
        resume_at(&marker)
    } else {
        allowed_at(&marker)
    }
}

fn marker_from(
    root: impl FnOnce() -> Result<PathBuf, String>,
    identity: impl FnOnce(&Path) -> Result<String, String>,
) -> Result<PathBuf, String> {
    let root = root()?;
    Ok(marker_for(&root, &identity(&root)?))
}

pub(super) fn marker_for(root: &Path, id: &str) -> PathBuf {
    root.join(format!("background-stopped-{id}"))
}
pub(crate) fn resume_background() -> Result<(), String> {
    background_gate(true)
}

pub(super) fn resume_at(marker: &Path) -> Result<(), String> {
    let span = logging::operation_span("xberg_runtime", "background_resume");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(
        event = "xberg_background_resume_started",
        "开始恢复后台自动启动状态"
    );
    let result = (|| match std::fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            tracing::warn!(
                event = "xberg_background_marker_remove_failed",
                stage = "marker_remove",
                error_code = e.raw_os_error(),
                "恢复后台启动标记失败"
            );
            Err(format!("恢复后台启动状态失败：{e}"))
        }
    })();
    if let Ok(()) = &result {
        tracing::debug!(
            event = "xberg_background_resume_completed",
            elapsed_ms = logging::elapsed_ms(started),
            "后台自动启动状态已恢复"
        );
    } else {
        tracing::warn!(
            event = "xberg_background_resume_failed",
            elapsed_ms = logging::elapsed_ms(started),
            "后台自动启动状态恢复失败"
        );
    }
    result
}
pub(crate) fn background_allowed() -> Result<(), String> {
    background_gate(false)
}

pub(super) fn allowed_at(marker: &Path) -> Result<(), String> {
    if marker.exists() {
        Err("后台已从托盘退出；重新打开秒启工具箱后自动启动".into())
    } else {
        Ok(())
    }
}
pub(crate) fn background_control(stop: bool) -> Result<Value, String> {
    background_command(BackgroundAction::Graceful { stop }, false)
}
pub(crate) fn background_control_for_update(stop: bool) -> Result<(), String> {
    background_control_for_update_with(
        stop,
        super::server::hosted_ownership(),
        || location(jchtools_foundation::app_paths::state_dir, identity_for),
        open_pipe, pipe_server_pid, maintenance_peer, exchange,
        |root, id| absent_start_lock(root, id).map(drop),
        super::server::wait_for_hosted_stop, process_wait,
    )
}

#[allow(clippy::too_many_arguments)]
fn background_control_for_update_with<T, P>(
    stop: bool,
    owned: Option<bool>,
    location: impl FnOnce() -> Result<(PathBuf, String), String>,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    verify_absent: impl FnOnce(&Path, &str) -> Result<(), String>,
    wait_hosted: impl FnOnce(Duration) -> Result<(), String>,
    process_wait: impl FnOnce(&P, u32) -> u32,
) -> Result<(), String> {
    update_in(stop, owned, location, |stop, root, id| {
        update_at(
            stop,
            id,
            open_pipe,
            server_pid,
            verify_peer,
            exchange,
            || verify_absent(root, id),
            wait_hosted,
            process_wait,
        )
    })
}

fn location(
    root: impl FnOnce() -> Result<PathBuf, String>,
    identity: impl FnOnce(&Path) -> Result<String, String>,
) -> Result<(PathBuf, String), String> {
    let root = root()?;
    let id = identity(&root)?;
    Ok((root, id))
}

fn update_in(
    stop: bool,
    owned: Option<bool>,
    location: impl FnOnce() -> Result<(PathBuf, String), String>,
    control: impl FnOnce(bool, &Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    if owned == Some(false) {
        return Ok(()); // 本宿主未拥有引擎，不探测或停止其他安装的引擎。
    }
    let (root, id) = location()?;
    control(stop, &root, &id)
}

fn open_pipe(name: &str) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).open(name)
}

#[cfg(test)]
pub(super) fn background_control_for_update_at(
    stop: bool,
    root: &Path,
    id: &str,
    open_pipe: &dyn Fn(&str) -> std::io::Result<File>,
    verify_peer: &dyn Fn(u32, bool) -> Option<OwnedHandle>,
) -> Result<(), String> {
    update_at(
        stop,
        id,
        open_pipe,
        pipe_server_pid,
        verify_peer,
        exchange,
        || absent_start_lock(root, id).map(drop),
        super::server::wait_for_hosted_stop,
        process_wait,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_at<T, P>(
    stop: bool,
    id: &str,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    verify_absent: impl FnOnce() -> Result<(), String>,
    wait_hosted: impl FnOnce(Duration) -> Result<(), String>,
    process_wait: impl FnOnce(&P, u32) -> u32,
) -> Result<(), String> {
    update_endpoint(
        stop,
        id,
        open_pipe,
        server_pid,
        verify_peer,
        exchange,
        verify_absent,
        |pid, peer| {
            wait_peer(
                pid,
                StopWait::Maintenance,
                wait_hosted,
                |millis| process_wait(&peer, millis),
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn update_endpoint<T, P>(
    stop: bool,
    id: &str,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    verify_absent: impl FnOnce() -> Result<(), String>,
    wait: impl FnOnce(u32, P) -> Result<(), String>,
) -> Result<(), String> {
    let pipe = match open_pipe(&pipe_for(id)) {
        Ok(pipe) => pipe,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return verify_absent(),
        Err(error) => return Err(format!("无法确认共享后台是否空闲：{error}")),
    };
    let (pid, peer) = server_pid(&pipe)
        .and_then(|pid| verify_peer(pid, stop).map(|peer| (pid, peer)))
        .ok_or("无法确认共享后台属于本安装；未停止后台")?;
    update_exchange(
        stop,
        |envelope, timeout| exchange(pipe, envelope, timeout),
        || wait(pid, peer),
    )
}

fn update_exchange(
    stop: bool,
    exchange: impl FnOnce(&Value, Duration) -> Result<Value, String>,
    wait: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let command = if stop {
        "broker-update-stop"
    } else {
        "broker-update-state"
    };
    let response = exchange(
        &json!({"request":{"id":"update-maintenance","command":command}}),
        Duration::from_secs(3),
    )?;
    let response = super::checked(response)?;
    if stop {
        if response["stopping"] != true {
            return Err("共享后台没有确认退出".into());
        }
        wait()?;
    }
    Ok(())
}

fn process_wait(peer: &OwnedHandle, timeout_ms: u32) -> u32 {
    // SAFETY: 已核验安装目录、用户及会话的管道对端仍由 peer 持有，且具有 SYNCHRONIZE。
    unsafe { WaitForSingleObject(peer.as_raw_handle(), timeout_ms) }
}

enum StopWait {
    Maintenance,
    Tray,
}

fn wait_peer(
    pid: u32,
    wait: StopWait,
    hosted: impl FnOnce(Duration) -> Result<(), String>,
    process_wait: impl FnOnce(u32) -> u32,
) -> Result<(), String> {
    let timeout = match wait {
        StopWait::Maintenance => 4,
        StopWait::Tray => 5,
    };
    if pid == std::process::id() {
        return hosted(Duration::from_secs(u64::from(timeout)));
    }
    if process_wait(timeout * 1_000) == WAIT_OBJECT_0 {
        return Ok(());
    }
    let reason = match wait {
        StopWait::Maintenance => "共享后台尚未退出；请稍后重试安装",
        StopWait::Tray => "共享代理仍在收尾，请稍后重试",
    };
    Err(reason.into())
}

/// 校验管道另一端属于同一安装；两个随包的 EXE 均可作为代理宿主。
pub(super) fn maintenance_peer(pid: u32, wait: bool) -> Option<OwnedHandle> {
    verified_peer(
        pid,
        wait,
        open_peer,
        peer_image,
        || jchtools_foundation::app_paths::application_directory().ok(),
        |handle| jchtools_foundation::process_identity::same_user_session(handle).ok(),
    )
}

fn verified_peer<T>(
    pid: u32,
    wait: bool,
    open: impl FnOnce(u32, u32) -> Option<T>,
    image: impl FnOnce(&T) -> Option<PathBuf>,
    install: impl FnOnce() -> Option<PathBuf>,
    same_session: impl FnOnce(&T) -> Option<bool>,
) -> Option<T> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | if wait { SYNCHRONIZE } else { 0 };
    let handle = open(pid, access)?;
    let peer = image(&handle)?;
    let install = install()?;
    (same_session(&handle)? && peer_image_accepted(&peer, &install)).then_some(handle)
}

fn open_peer(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: 参数为按值传递的权限与进程 ID，不请求终止权限。
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: 唯一拥有成功打开的非空句柄，离开作用域时由 OwnedHandle 释放。
    Some(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn peer_image(handle: &OwnedHandle) -> Option<PathBuf> {
    canonical_peer_image(|path, len| {
        // SAFETY: 句柄仍由 handle 持有，两个输出缓冲均可写且长度匹配。
        (unsafe { QueryFullProcessImageNameW(handle.as_raw_handle(), 0, path.as_mut_ptr(), len) })
            != 0
    })
}

fn canonical_peer_image(query: impl FnOnce(&mut [u16], &mut u32) -> bool) -> Option<PathBuf> {
    let mut path = vec![0; 32_768];
    let mut len = 32_768;
    if !query(&mut path, &mut len) {
        return None;
    }
    std::fs::canonicalize(OsString::from_wide(&path[..len as usize])).ok()
}

pub(super) fn peer_image_accepted(peer: &Path, install: &Path) -> bool {
    use jchtools_foundation::app_identity::{BACKGROUND_EXE, DESKTOP_EXE};

    let Some(binary) = peer.file_name() else {
        return false;
    };

    peer.parent() == Some(install)
        && (binary.eq_ignore_ascii_case(DESKTOP_EXE) || binary.eq_ignore_ascii_case(BACKGROUND_EXE))
}

enum BackgroundAction {
    Graceful { stop: bool },
    ForceStop,
}

pub(crate) fn force_background_exit() -> Result<Value, String> {
    background_command(BackgroundAction::ForceStop, false)
}

pub(crate) fn tray_background_control(stop: bool) -> Result<Value, String> {
    background_command(BackgroundAction::Graceful { stop }, true)
}

pub(crate) fn tray_force_background_exit() -> Result<Value, String> {
    background_command(BackgroundAction::ForceStop, true)
}
pub(crate) fn activate_bundled_runtime(root: &Path, preserve_media: bool) -> Result<(), String> {
    activate_with(root, preserve_media, connect, exchange)
}

fn activate_with<T>(
    root: &Path,
    preserve_media: bool,
    connect: impl FnOnce(bool, Instant) -> Result<T, String>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
) -> Result<(), String> {
    let root =
        std::fs::canonicalize(root).map_err(|error| format!("随包 Xberg 目录不可读：{error}"))?;
    let timeout = Duration::from_secs(60);
    let operation_id = logging::new_operation_id();
    let envelope = json!({
        "runtime_dir": root,
        "request": {"id": operation_id, "command": "broker-activate-bundled", "preserve_media": preserve_media},
        "diagnostic": {"operation_id": operation_id, "caller_pid": std::process::id()}
    });
    let pipe = connect(true, Instant::now() + timeout)?;
    let response = exchange(pipe, &envelope, timeout)?;
    super::checked(response).map(|_| ())
}

fn background_command(action: BackgroundAction, tray: bool) -> Result<Value, String> {
    background_command_with(
        action,
        tray,
        if tray { super::server::hosted_ownership() } else { None },
        || location(jchtools_foundation::app_paths::state_dir_unlogged, identity_for),
        open_pipe, pipe_server_pid, maintenance_peer, exchange,
        super::server::wait_for_hosted_stop, process_wait,
    )
}

#[allow(clippy::too_many_arguments)]
fn background_command_with<T, P>(
    action: BackgroundAction,
    tray: bool,
    owned: Option<bool>,
    location: impl FnOnce() -> Result<(PathBuf, String), String>,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    wait_hosted: impl FnOnce(Duration) -> Result<(), String>,
    process_wait: impl FnOnce(&P, u32) -> u32,
) -> Result<Value, String> {
    control_in(
        action,
        tray,
        owned,
        location,
        |command, tray, root, id| {
            control_at(
                command,
                tray,
                root,
                id,
                open_pipe,
                server_pid,
                verify_peer,
                exchange,
                wait_hosted,
                process_wait,
            )
        },
    )
}

fn control_in(
    action: BackgroundAction,
    tray: bool,
    owned: Option<bool>,
    location: impl FnOnce() -> Result<(PathBuf, String), String>,
    control: impl FnOnce(&str, bool, &Path, &str) -> Result<Value, String>,
) -> Result<Value, String> {
    if tray && owned == Some(false) {
        return Ok(json!({"ok":true,"running":false,"active":0}));
    }
    let (root, id) = location()?;
    let command = match action {
        BackgroundAction::Graceful { stop: false } => "broker-state",
        BackgroundAction::Graceful { stop: true } => "broker-stop",
        BackgroundAction::ForceStop => "broker-force-stop",
    };
    control(command, tray, &root, &id)
}

#[cfg(test)]
pub(super) fn background_command_at(
    command: &str,
    tray: bool,
    root: &Path,
    id: &str,
    open_pipe: &dyn Fn(&str) -> std::io::Result<File>,
) -> Result<Value, String> {
    control_at(
        command,
        tray,
        root,
        id,
        open_pipe,
        pipe_server_pid,
        maintenance_peer,
        exchange,
        super::server::wait_for_hosted_stop,
        process_wait,
    )
}

#[allow(clippy::too_many_arguments)]
fn control_at<T, P>(
    command: &str,
    tray: bool,
    root: &Path,
    id: &str,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    wait_hosted: impl FnOnce(Duration) -> Result<(), String>,
    process_wait: impl FnOnce(&P, u32) -> u32,
) -> Result<Value, String> {
    control_endpoint(
        command,
        tray,
        root,
        id,
        open_pipe,
        server_pid,
        verify_peer,
        exchange,
        |pid, peer| {
            wait_peer(
                pid,
                StopWait::Tray,
                wait_hosted,
                |millis| process_wait(&peer, millis),
            )
        },
    )
}

fn absent_start_lock(root: &Path, id: &str) -> Result<Option<File>, String> {
    let path = root.join(format!("xberg-{id}.lock"));
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(lock) => {
            fs2::FileExt::try_lock_exclusive(&lock)
                .map_err(|_| "共享代理正在启动或收尾，请稍后重试")?;
            Ok(Some(lock))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法确认共享代理状态：{error}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn control_endpoint<T, P>(
    command: &str,
    tray: bool,
    root: &Path,
    id: &str,
    open_pipe: impl FnOnce(&str) -> std::io::Result<T>,
    server_pid: impl FnOnce(&T) -> Option<u32>,
    verify_peer: impl FnOnce(u32, bool) -> Option<P>,
    exchange: impl FnOnce(T, &Value, Duration) -> Result<Value, String>,
    wait: impl FnOnce(u32, P) -> Result<(), String>,
) -> Result<Value, String> {
    let operation_id = logging::new_operation_id();
    let span =
        logging::operation_span_with_id("xberg_runtime", "background_control", &operation_id);
    let _entered = span.enter();
    let started = Instant::now();
    let mut stage = "connect";
    tracing::info!(
        event = "xberg_background_control_started",
        command = super::diagnostic_command(Some(command)),
        "后台控制请求开始"
    );
    let result = (|| {
        let pipe = match open_pipe(&pipe_for(id)) {
            Ok(pipe) => pipe,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 代理在创建管道前已取得独占锁；此时不能把尚未就绪误报成已退出。
                let _idle = if tray { absent_start_lock(root, id)? } else { None };
                let response = json!({"ok":true,"running":false,"active":0});
                if command != "broker-state" {
                    stage = "stopped_marker";
                    write_stopped_marker(&marker_for(root, id))?;
                }
                return Ok(response);
            }
            Err(e) => {
                tracing::warn!(
                    event = "xberg_background_connect_failed",
                    error_code = e.raw_os_error(),
                    "后台控制连接失败"
                );
                return Err(format!("后台控制连接失败：{e}"));
            }
        };
        let server_pid = server_pid(&pipe);
        let peer = if tray {
            Some(
                server_pid
                    .and_then(|pid| verify_peer(pid, true).map(|peer| (pid, peer)))
                    .ok_or("无法确认共享引擎属于本安装，未停止")?,
            )
        } else {
            None
        };
        control_exchange(
            command,
            &marker_for(root, id),
            &operation_id,
            &mut stage,
            |envelope, timeout| exchange(pipe, envelope, timeout),
            peer.map(|(pid, process)| move || wait(pid, process)),
        )
    })();
    if let Ok(response) = &result {
        log_response(
            "background_control",
            super::diagnostic_command(Some(command)),
            response,
            started,
            None,
        );
    } else {
        tracing::warn!(
            event = "xberg_background_control_failed",
            stage,
            elapsed_ms = logging::elapsed_ms(started),
            "后台控制请求失败"
        );
    }
    result
}

fn control_exchange(
    command: &str,
    marker: &Path,
    operation_id: &str,
    stage: &mut &'static str,
    exchange: impl FnOnce(&Value, Duration) -> Result<Value, String>,
    wait: Option<impl FnOnce() -> Result<(), String>>,
) -> Result<Value, String> {
    *stage = "exchange";
    let mut response = exchange(
        &json!({"request":{"id":"background-control", "command":command},"diagnostic":{"operation_id":operation_id,"caller_pid":std::process::id()}}),
        QUERY_TIMEOUT,
    )?;
    // 只有代理确认接受停止（或已明确不在运行）后才阻止后续自动拉起。
    // 拒绝、协议错误和 IPC 失败都保留当前后台状态，避免一次失败的退出请求
    // 把仍在运行的服务永久标成 stopped。
    if should_mark_background_stopped(command, &response) {
        *stage = "stopped_marker";
        write_stopped_marker(marker)?;
        if let Some(wait) = wait {
            *stage = "wait_broker";
            wait()?;
            response["running"] = Value::Bool(false);
        }
    }
    Ok(response)
}

pub(super) fn should_mark_background_stopped(command: &str, response: &Value) -> bool {
    command != "broker-state"
        && response["ok"] == true
        && (response["stopping"] == true || response["running"] == false)
}

pub(super) fn write_stopped_marker(marker: &Path) -> Result<(), String> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            tracing::warn!(
                event = "xberg_stopped_marker_failed",
                stage = "stopped_marker",
                operation = "create_directory",
                error_type = ?error.kind(),
                error_code = ?error.raw_os_error(),
                "无法准备共享后台停止标记目录"
            );
            error.to_string()
        })?;
    }
    std::fs::write(marker, b"stopped").map_err(|error| {
        tracing::warn!(
            event = "xberg_stopped_marker_failed",
            stage = "stopped_marker",
            operation = "write",
            error_type = ?error.kind(),
            error_code = ?error.raw_os_error(),
            "无法写入共享后台停止标记"
        );
        error.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_background_gate_does_not_resume_when_current_session_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let state_root = || Ok(root.path().to_owned());
        let identity = |path: &Path| identity_in(path, || Some(8));
        let marker = marker_from(state_root, identity).unwrap();
        write_stopped_marker(&marker).unwrap();

        let error = gate_in(true, state_root, |path| identity_in(path, || None)).unwrap_err();
        assert!(error.contains("无法查询 Windows 登录会话"));
        assert!(gate_in(false, state_root, identity)
            .unwrap_err()
            .contains("从托盘退出"));
        gate_in(true, state_root, identity).unwrap();
        assert!(gate_in(false, state_root, identity).is_ok());
        assert!(!marker.exists());
    }

    #[test]
    fn control_actions_do_not_escalate_graceful_stop_or_treat_query_as_exit() {
        let root = tempfile::tempdir().unwrap();
        let marker = marker_for(root.path(), "active");
        let dispatch = |action| {
            control_in(
                action,
                false,
                None,
                || Ok((root.path().to_path_buf(), "active".into())),
                |command, tray, root, id| {
                    control_endpoint(
                        command,
                        tray,
                        root,
                        id,
                        |_| Ok(()),
                        |_| Some(99),
                        |_, _| panic!("常规控制不等待托盘核验"),
                        |(), envelope, _| match envelope["request"]["command"].as_str() {
                            Some("broker-state") => Ok(json!({
                                "ok":true,"running":true,"active":1,"stopping":true
                            })),
                            Some("broker-stop") => Ok(json!({
                                "ok":false,"running":true,"active":1,"error":"active requests"
                            })),
                            Some("broker-force-stop") => Ok(json!({
                                "ok":true,"running":true,"stopping":true
                            })),
                            command => panic!("意外的后台控制操作：{command:?}"),
                        },
                        |_, ()| panic!("只有托盘应等进程退出"),
                    )
                },
            )
            .unwrap()
        };
        assert_eq!(
            dispatch(BackgroundAction::Graceful { stop: false })["active"],
            1
        );
        assert!(allowed_at(&marker).is_ok(), "状态查询不能禁用后台");
        assert_eq!(
            dispatch(BackgroundAction::Graceful { stop: true })["error"],
            "active requests"
        );
        assert!(
            allowed_at(&marker).is_ok(),
            "正常停止被拒绝时不得回退到强制退出"
        );
        assert_eq!(dispatch(BackgroundAction::ForceStop)["stopping"], true);
        assert!(allowed_at(&marker).is_err());
    }

    #[test]
    fn tray_stop_refuses_unreadable_start_lock_when_pipe_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let id = "locked";
        // 启动锁必须是文件；原位置被目录占用时不能把检查失败误报成已退出。
        std::fs::create_dir(root.path().join("xberg-locked.lock")).unwrap();
        let result = background_command_at("broker-stop", true, root.path(), id, &|_| {
            Err(std::io::ErrorKind::NotFound.into())
        });
        assert!(result.unwrap_err().contains("无法确认共享代理状态"));
        assert!(allowed_at(&marker_for(root.path(), id)).is_ok());
    }

    #[test]
    fn maintenance_external_exit_timeout_blocks_update_without_a_tray_exit_marker() {
        let root = tempfile::tempdir().unwrap();
        let pid = std::process::id().wrapping_add(1);
        let result = update_endpoint(
            true,
            "maintenance",
            |_| Ok(()),
            |_| Some(pid),
            |_, wait| wait.then_some(()),
            |(), _, _| Ok(json!({"ok":true,"stopping":true})),
            || panic!("已连接不探测启动锁"),
            |observed, ()| {
                wait_peer(
                    observed,
                    StopWait::Maintenance,
                    |_| panic!("不能用本宿主的退出状态确认远端退出"),
                    |_| windows_sys::Win32::Foundation::WAIT_TIMEOUT,
                )
            },
        );
        assert!(result.unwrap_err().contains("请稍后重试安装"));
        assert!(allowed_at(&marker_for(root.path(), "maintenance")).is_ok());
    }

    #[test]
    fn stop_marker_only_disables_its_session_and_lookup_failure_is_not_absence() {
        let root = tempfile::tempdir().unwrap();
        let marker = |session| {
            marker_from(
                || Ok(root.path().to_path_buf()),
                |path| identity_in(path, || session),
            )
        };
        let stopped = marker(Some(17)).unwrap();
        let other = marker(Some(18)).unwrap();
        write_stopped_marker(&stopped).unwrap();
        assert!(allowed_at(&stopped).is_err());
        assert!(allowed_at(&other).is_ok());
        assert!(marker(None)
            .unwrap_err()
            .contains("无法查询 Windows 登录会话"));
        resume_at(&stopped).unwrap();
        assert!(allowed_at(&stopped).is_ok());
    }

    #[test]
    fn background_owner_guard_does_not_touch_a_different_hosts_engine() {
        let state = control_in(
            BackgroundAction::ForceStop,
            true,
            Some(false),
            || panic!("不能无故查询账户和安装状态"),
            |_, _, _, _| panic!("不能向其他宿主发送退出命令"),
        )
        .unwrap();
        assert_eq!(state, json!({"ok":true,"running":false,"active":0}));
        update_in(
            true,
            Some(false),
            || panic!("维护不能查询其他宿主"),
            |_, _, _| panic!("维护不能停止其他宿主"),
        )
        .unwrap();

        let root = tempfile::tempdir().unwrap();
        let local = || {
            location(
                || Ok(root.path().to_path_buf()),
                |path| identity_in(path, || Some(17)),
            )
        };
        update_in(true, Some(true), local, |stop, _, id| {
            update_endpoint(
                stop,
                id,
                |_| Err::<(), _>(std::io::ErrorKind::NotFound.into()),
                |_| panic!("无管道不能核验进程"),
                |_, _| None::<()>,
                |_, _, _| panic!("无管道不能发布维护命令"),
                || Ok(()),
                |_, _| panic!("无后台不能等待"),
            )
        })
        .unwrap();
        assert!(allowed_at(&marker_for(
            root.path(),
            &identity_in(root.path(), || Some(17)).unwrap()
        ))
        .is_ok());
    }

    #[test]
    fn peer_image_query_canonicalizes_a_unicode_install_path_and_refuses_unreadable_image() {
        use std::os::windows::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("运行目录");
        std::fs::create_dir(&directory).unwrap();
        let image = directory.join("JchTools.exe");
        std::fs::write(&image, b"synthetic image").unwrap();
        let result = |image: &Path, available| {
            canonical_peer_image(|buffer, len| {
                let path: Vec<u16> = image.as_os_str().encode_wide().collect();
                buffer[..path.len()].copy_from_slice(&path);
                *len = u32::try_from(path.len()).unwrap();
                available
            })
        };
        let canonical = result(&image, true).unwrap();
        assert!(peer_image_accepted(
            &canonical,
            &directory.canonicalize().unwrap()
        ));
        assert!(
            result(&image, false).is_none(),
            "不能接受失败查询留下的输出"
        );
        assert!(result(&directory.join("missing.exe"), true).is_none());
        assert!(!peer_image_accepted(Path::new(""), &directory));
    }

    #[test]
    fn peer_verification_fails_closed_on_unreadable_identity_or_other_session() {
        let install = Path::new("offline-install");
        for (opened, readable, same_session, image, expected) in [
            (false, true, Some(true), install.join("JchTools.exe"), false),
            (true, false, Some(true), install.join("JchTools.exe"), false),
            (true, true, None, install.join("JchTools.exe"), false),
            (true, true, Some(false), install.join("JchTools.exe"), false),
            (
                true,
                true,
                Some(true),
                Path::new("other").join("JchTools.exe"),
                false,
            ),
            (
                true,
                true,
                Some(true),
                install.join("JchTools.Background.exe"),
                true,
            ),
            (
                true,
                true,
                Some(true),
                Path::new("other").join("JchTools.Background.exe"),
                false,
            ),
            (
                true,
                true,
                Some(true),
                install.join("snap-ocr-worker.exe"),
                false,
            ),
        ] {
            let peer = verified_peer(
                19,
                true,
                |_, _| opened.then_some(()),
                |_| readable.then_some(image),
                || Some(install.to_path_buf()),
                |_| same_session,
            );
            assert_eq!(peer.is_some(), expected);
        }
    }

    #[test]
    fn tray_waits_for_its_verified_peer_but_never_announces_a_timed_out_exit() {
        let root = tempfile::tempdir().unwrap();
        let marker = marker_for(root.path(), "tray");
        let external_pid = std::process::id().wrapping_add(1);
        for (pid, timed_out) in [
            (external_pid, true),
            (external_pid, false),
            (std::process::id(), false),
        ] {
            let result = control_in(
                BackgroundAction::Graceful { stop: true },
                true,
                Some(true),
                || Ok((root.path().to_path_buf(), "tray".into())),
                |command, tray, root, id| {
                    control_endpoint(
                        command,
                        tray,
                        root,
                        id,
                        |_| Ok(pid),
                        |pipe| Some(*pipe),
                        |verified, _| (verified == pid).then_some(verified),
                        |_, envelope, _| {
                            assert_eq!(envelope["request"]["command"], "broker-stop");
                            Ok(json!({"ok":true,"running":true,"stopping":true}))
                        },
                        |server, handle| {
                            assert_eq!(handle, pid, "须等待已验证的对端");
                            assert!(allowed_at(&marker).is_err(), "收尾期间应阻止重新启动");
                            wait_peer(
                                server,
                                StopWait::Tray,
                                |_| {
                                    assert_eq!(pid, std::process::id());
                                    Ok(())
                                },
                                |_| {
                                    assert_eq!(pid, external_pid);
                                    if timed_out {
                                        258
                                    } else {
                                        WAIT_OBJECT_0
                                    }
                                },
                            )
                        },
                    )
                },
            );
            if timed_out {
                assert!(result.unwrap_err().contains("仍在收尾"));
            } else {
                assert_eq!(result.unwrap()["running"], false);
            }
            resume_at(&marker).unwrap();
        }
    }

    #[test]
    fn maintenance_online_uses_confirmed_exit_and_never_stops_unverified_peer() {
        let root = tempfile::tempdir().unwrap();
        let marker = marker_for(root.path(), "update");
        let pid = std::process::id().wrapping_add(1);
        for (verified, stop) in [(false, true), (true, false), (true, true)] {
            let result = update_endpoint(
                stop,
                "update",
                |_| Ok(pid),
                |pipe| Some(*pipe),
                |_, wait| {
                    assert_eq!(wait, stop, "查询不应要求额外的同步权限");
                    verified.then_some(pid)
                },
                |_, envelope, _| {
                    assert!(verified, "不允许向未经核验的对端发维护命令");
                    if stop {
                        assert_eq!(envelope["request"]["command"], "broker-update-stop");
                        Ok(json!({"ok":true,"stopping":true}))
                    } else {
                        assert_eq!(envelope["request"]["command"], "broker-update-state");
                        Ok(json!({"ok":true,"active":0}))
                    }
                },
                || panic!("已连接不探测启动锁"),
                |id, handle| {
                    assert!(stop && verified, "查询或失败后不得等待后台退出");
                    assert_eq!(handle, id);
                    assert!(allowed_at(&marker).is_ok());
                    wait_peer(
                        id,
                        StopWait::Maintenance,
                        |_| panic!("非本宿主不得观察本宿主的运行状态"),
                        |_| WAIT_OBJECT_0,
                    )
                },
            );
            assert_eq!(result.is_ok(), verified);
            assert!(allowed_at(&marker).is_ok());
        }
    }

    #[test]
    fn refused_or_disconnected_stop_does_not_disable_automatic_start() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("stopped");
        for wire in [
            Ok(json!({"ok":false,"running":false,"error":"active requests"})),
            Err("pipe disconnected".to_owned()),
        ] {
            let mut stage = "connect";
            let result = control_exchange(
                "broker-stop",
                &marker,
                "synthetic-operation",
                &mut stage,
                |request, _| {
                    assert_eq!(request["request"]["command"], "broker-stop");
                    wire.clone()
                },
                Some(|| panic!("未收到停止确认不得等待进程退出")),
            );
            assert_eq!(result, wire);
            assert!(allowed_at(&marker).is_ok());
        }
    }

    #[test]
    fn confirmed_tray_stop_records_intent_before_wait_and_only_reports_exit_after_wait() {
        let root = tempfile::tempdir().unwrap();
        for exit in [true, false] {
            let marker = root
                .path()
                .join(if exit { "exited" } else { "still-stopping" });
            let mut stage = "connect";
            let result = control_exchange(
                "broker-force-stop",
                &marker,
                "synthetic-operation",
                &mut stage,
                |envelope, _| {
                    assert_eq!(envelope["request"]["command"], "broker-force-stop");
                    assert!(allowed_at(&marker).is_ok());
                    Ok(json!({"ok":true,"running":true,"stopping":true}))
                },
                Some(|| {
                    assert!(allowed_at(&marker).is_err(), "收尾期间不得重新启动");
                    if exit {
                        Ok(())
                    } else {
                        Err("共享代理仍在收尾".into())
                    }
                }),
            );
            if exit {
                assert_eq!(result.unwrap()["running"], false);
            } else {
                assert_eq!(result.unwrap_err(), "共享代理仍在收尾");
            }
            assert!(allowed_at(&marker).is_err());
        }
    }

    #[test]
    fn maintenance_requires_stop_confirmation_and_ignores_stop_fields_on_query() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("maintenance-stop");
        update_exchange(
            false,
            |envelope, _| {
                assert_eq!(envelope["request"]["command"], "broker-update-state");
                Ok(json!({"ok":true,"stopping":true}))
            },
            || panic!("查询不得等待后台退出"),
        )
        .unwrap();
        assert!(allowed_at(&marker).is_ok());

        for (response, expected) in [
            (
                json!({"ok":false,"stopping":true,"error":"active requests"}),
                "active requests",
            ),
            (json!({"ok":true,"running":false}), "没有确认退出"),
        ] {
            let error = update_exchange(
                true,
                |envelope, _| {
                    assert_eq!(envelope["request"]["command"], "broker-update-stop");
                    Ok(response)
                },
                || panic!("拒绝或缺少确认不得等待后台退出"),
            )
            .unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(allowed_at(&marker).is_ok());
        }

        for stop_result in [Err("退出超时".into()), Ok(())] {
            let result = update_exchange(
                true,
                |_, _| Ok(json!({"ok":true,"stopping":true})),
                || stop_result.clone(),
            );
            assert_eq!(result, stop_result);
            assert!(allowed_at(&marker).is_ok());
        }
    }

    #[test]
    fn stop_marker_failure_does_not_report_stopped_and_failed_resume_does_not_allow_start() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("regular-file");
        std::fs::write(&file, b"occupied parent").unwrap();
        let directory = root.path().join("directory-instead-of-marker");
        std::fs::create_dir(&directory).unwrap();

        for marker in [file.join("cannot-create"), directory.clone()] {
            let mut stage = "connect";
            assert!(control_exchange(
                "broker-stop",
                &marker,
                "synthetic-operation",
                &mut stage,
                |_, _| Ok(json!({"ok":true,"stopping":true})),
                Some(|| panic!("不能成功持久化时不得报告停止")),
            )
            .is_err());
        }
        assert!(resume_at(&directory)
            .unwrap_err()
            .contains("恢复后台启动状态失败"));
        assert!(allowed_at(&directory).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"occupied parent");
    }

    #[test]
    fn background_failure_logs_distinguish_connection_and_marker_write_without_remote_details() {
        use super::super::super::test_diagnostics::capture;

        let root = tempfile::tempdir().unwrap();
        let id = "unwritable-marker";
        std::fs::create_dir(marker_for(root.path(), id)).unwrap();
        let (_, events) = capture(|| {
            let denied = background_command_at("broker-stop", true, root.path(), id, &|_| {
                Err(std::io::Error::from_raw_os_error(5))
            });
            assert!(denied.unwrap_err().contains("后台控制连接失败"));

            let failed = control_endpoint(
                "broker-stop",
                true,
                root.path(),
                id,
                |_| Ok(()),
                |_| Some(31),
                |_, _| Some(()),
                |_, _, _| Ok(json!({"ok":true,"stopping":true,"markdown":"private-engine-log"})),
                |_, _| panic!("写入停止标记失败，不得声称已退出"),
            );
            assert!(failed.is_err());
        });
        for expected in ["connect", "stopped_marker"] {
            assert!(events.iter().any(|fields| {
                fields
                    .get("event")
                    .is_some_and(|name| name == "xberg_background_control_failed")
                    && fields["stage"] == expected
            }));
        }
        assert!(events.iter().any(|fields| {
            fields
                .get("event")
                .is_some_and(|name| name == "xberg_stopped_marker_failed")
                && fields["operation"] == "write"
        }));
        assert!(events
            .iter()
            .flat_map(|event| event.values())
            .all(|field| !field.contains("private-engine-log")));
    }

    #[test]
    fn runtime_activation_does_not_submit_when_directory_or_connection_fails() {
        let root = tempfile::tempdir().unwrap();
        let unavailable = root.path().join("missing");
        let error = activate_with::<()>(
            &unavailable,
            true,
            |_, _| panic!("目录不可访问时不得连接共享后台"),
            |(), _, _| panic!("目录不可访问时不得发送激活"),
        )
        .unwrap_err();
        assert!(error.contains("随包 Xberg 目录不可读"));
        let error = activate_with::<()>(
            root.path(),
            false,
            |_, _| Err("共享后台已停止".into()),
            |(), _, _| panic!("连接失败时不得发送激活"),
        )
        .unwrap_err();
        assert_eq!(error, "共享后台已停止");
    }

    #[test]
    fn runtime_activation_respects_preserve_media_and_remote_rejection() {
        let root = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(root.path()).unwrap();
        for preserve_media in [true, false] {
            let result = activate_with(
                root.path(),
                preserve_media,
                |_, _| Ok(()),
                |(), envelope, _| {
                    assert_eq!(envelope["runtime_dir"], json!(canonical));
                    assert_eq!(envelope["request"]["command"], "broker-activate-bundled");
                    assert_eq!(envelope["request"]["preserve_media"], preserve_media);
                    assert_eq!(
                        envelope["request"]["id"],
                        envelope["diagnostic"]["operation_id"]
                    );
                    if preserve_media {
                        Ok(json!({"ok":true}))
                    } else {
                        Ok(
                            json!({"ok":false,"error_kind":"shared_runtime","error":"active document"}),
                        )
                    }
                },
            );
            if preserve_media {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().contains("active document"));
            }
        }
    }

    #[test]
    fn identity_and_gate_injected_boundaries_report_directory_and_session_failures() {
        let root = tempfile::tempdir().unwrap();
        let state_root = root.path().to_path_buf();
        let error = identity_on(
            || -> Result<PathBuf, String> { Err("状态目录不可读".into()) },
            || -> Option<u32> { panic!("目录失败后不得查询登录会话") },
        )
        .unwrap_err();
        assert_eq!(error, "状态目录不可读");
        let error = pipe_name_on(
            || -> Result<PathBuf, String> { Err("状态目录不可读".into()) },
            || -> Option<u32> { panic!("目录失败后不得查询登录会话") },
        )
        .unwrap_err();
        assert_eq!(error, "状态目录不可读");
        let error = background_gate_on(
            true,
            || -> Result<PathBuf, String> { Err("状态目录不可读".into()) },
            || -> Option<u32> { panic!("目录失败后不得查询登录会话") },
        )
        .unwrap_err();
        assert_eq!(error, "状态目录不可读");

        let pipe = |session: Option<u32>| -> Result<String, String> {
            pipe_name_on(
                || -> Result<PathBuf, String> { Ok(state_root.clone()) },
                || session,
            )
        };
        let first = pipe(Some(11)).unwrap();
        assert_eq!(first, pipe(Some(11)).unwrap());
        assert_ne!(
            first,
            pipe(Some(12)).unwrap(),
            "不同登录会话不能复用同一管道名"
        );
        assert!(first.starts_with(r"\\.\pipe\jchtools-xberg-"));
        assert!(pipe(None)
            .unwrap_err()
            .contains("无法查询 Windows 登录会话"));

        let gate = |resume: bool, session: Option<u32>| -> Result<(), String> {
            background_gate_on(
                resume,
                || -> Result<PathBuf, String> { Ok(state_root.clone()) },
                || session,
            )
        };
        assert!(gate(false, None)
            .unwrap_err()
            .contains("无法查询 Windows 登录会话"));
        gate(false, Some(11)).expect("无停止标记且会话明确时允许启动");
    }

    #[test]
    fn maintenance_boundaries_report_location_identity_and_exit_decisions() {
        let root = tempfile::tempdir().unwrap();
        let error = background_control_for_update_with(
            true,
            Some(true),
            || -> Result<(PathBuf, String), String> { Err("维护状态目录不可读".into()) },
            |_| -> std::io::Result<()> { panic!("目录失败不得打开管道") },
            |_| -> Option<u32> { panic!("目录失败不得查询进程") },
            |_, _| -> Option<()> { panic!("目录失败不得核验对端") },
            |(), _, _| -> Result<Value, String> { panic!("目录失败不得发送维护命令") },
            |_, _| -> Result<(), String> { panic!("目录失败不得探测启动锁") },
            |_| -> Result<(), String> { panic!("目录失败不得等待宿主") },
            |_, _| -> u32 { panic!("目录失败不得等待进程") },
        )
        .unwrap_err();
        assert_eq!(error, "维护状态目录不可读");

        let install = root.path().join("install");
        let wrong_install = root.path().join("other-install");
        let state = root.path().join("state");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&wrong_install).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let remote_pid = std::process::id().wrapping_add(1);
        let wrong_image = wrong_install.join("JchTools.exe");
        let error = background_control_for_update_with(
            true,
            Some(true),
            || -> Result<(PathBuf, String), String> {
                Ok((state.clone(), "maintenance".into()))
            },
            |name| {
                assert!(name.ends_with("maintenance"), "{name}");
                Ok("pipe-handle")
            },
            |_| Some(remote_pid),
            move |pid, wait| {
                assert_eq!(pid, remote_pid);
                assert!(wait, "维护停止必须取得可等待的核验句柄");
                verified_peer(
                    pid,
                    wait,
                    |_, access| {
                        assert_ne!(access & SYNCHRONIZE, 0);
                        Some("peer-handle")
                    },
                    |_| Some(wrong_image.clone()),
                    || Some(install.clone()),
                    |_| Some(true),
                )
            },
            |_, _, _| -> Result<Value, String> { panic!("对端身份不匹配不得发送命令") },
            |_, _| -> Result<(), String> { panic!("已连接不得探测启动锁") },
            |_| -> Result<(), String> { panic!("身份不匹配不得等待宿主") },
            |_, _| -> u32 { panic!("身份不匹配不得等待进程") },
        )
        .unwrap_err();
        assert!(error.contains("无法确认共享后台属于本安装"), "{error}");

        for (wait_result, expected_ok) in [(WAIT_OBJECT_0, true), (u32::MAX, false)] {
            let result = background_control_for_update_with(
                true,
                Some(true),
                || -> Result<(PathBuf, String), String> {
                    Ok((state.clone(), "maintenance".into()))
                },
                |_| Ok("pipe-handle"),
                |_| Some(remote_pid),
                |_, wait| {
                    assert!(wait);
                    Some("peer-handle")
                },
                |pipe, envelope, timeout| {
                    assert_eq!(pipe, "pipe-handle");
                    assert_eq!(timeout, Duration::from_secs(3));
                    assert_eq!(envelope["request"]["command"], "broker-update-stop");
                    Ok(json!({"ok":true,"stopping":true}))
                },
                |_, _| -> Result<(), String> { panic!("已连接不得探测启动锁") },
                |_| -> Result<(), String> { panic!("远端进程不得等待本宿主") },
                |peer, millis| {
                    assert_eq!(*peer, "peer-handle");
                    assert_eq!(millis, 4_000);
                    wait_result
                },
            );
            if expected_ok {
                result.expect("进程退出码为零才报告维护停止成功");
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("请稍后重试安装"), "{error}");
            }
        }

        let self_pid = std::process::id();
        let error = background_control_for_update_with(
            true,
            Some(true),
            || -> Result<(PathBuf, String), String> {
                Ok((state.clone(), "maintenance".into()))
            },
            |_| Ok("pipe-handle"),
            |_| Some(self_pid),
            |_, wait| {
                assert!(wait);
                Some("peer-handle")
            },
            |_, envelope, _| {
                assert_eq!(envelope["request"]["command"], "broker-update-stop");
                Ok(json!({"ok":true,"stopping":true}))
            },
            |_, _| -> Result<(), String> { panic!("已连接不得探测启动锁") },
            |timeout| {
                assert_eq!(timeout, Duration::from_secs(4));
                Err("共享宿主仍在收尾".into())
            },
            |_, _| -> u32 { panic!("本宿主退出不得等待自身进程") },
        )
        .unwrap_err();
        assert_eq!(error, "共享宿主仍在收尾");
    }

    #[test]
    fn tray_boundaries_verify_peer_and_wait_for_process_exit_before_reporting_stopped() {
        let root = tempfile::tempdir().unwrap();
        let error = background_command_with(
            BackgroundAction::Graceful { stop: true },
            true,
            Some(true),
            || -> Result<(PathBuf, String), String> { Err("托盘状态目录不可读".into()) },
            |_| -> std::io::Result<()> { panic!("目录失败不得打开管道") },
            |_| -> Option<u32> { panic!("目录失败不得查询进程") },
            |_, _| -> Option<()> { panic!("目录失败不得核验对端") },
            |(), _, _| -> Result<Value, String> { panic!("目录失败不得发送托盘命令") },
            |_| -> Result<(), String> { panic!("目录失败不得等待宿主") },
            |_, _| -> u32 { panic!("目录失败不得等待进程") },
        )
        .unwrap_err();
        assert_eq!(error, "托盘状态目录不可读");

        let install = root.path().join("install");
        let other = root.path().join("other-install");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let remote_pid = std::process::id().wrapping_add(1);
        let marker = marker_for(root.path(), "tray-boundary");
        let error = background_command_with(
            BackgroundAction::Graceful { stop: true },
            true,
            Some(true),
            || -> Result<(PathBuf, String), String> {
                Ok((root.path().to_path_buf(), "tray-boundary".into()))
            },
            |_| Ok("pipe-handle"),
            |_| Some(remote_pid),
            move |pid, wait| {
                assert_eq!(pid, remote_pid);
                assert!(wait, "托盘停止必须核验可等待句柄");
                verified_peer(
                    pid,
                    wait,
                    |_, access| {
                        assert_ne!(access & SYNCHRONIZE, 0);
                        Some("peer-handle")
                    },
                    |_| Some(other.join("JchTools.exe")),
                    || Some(install.clone()),
                    |_| Some(true),
                )
            },
            |_, _, _| -> Result<Value, String> { panic!("身份不匹配不得发送托盘命令") },
            |_| -> Result<(), String> { panic!("身份不匹配不得等待宿主") },
            |_, _| -> u32 { panic!("身份不匹配不得等待进程") },
        )
        .unwrap_err();
        assert!(error.contains("无法确认共享引擎属于本安装"), "{error}");
        assert!(!marker.exists(), "未核验对端不得写入停止标记");

        for (wait_result, expected_ok) in [(WAIT_OBJECT_0, true), (u32::MAX, false)] {
            resume_at(&marker).unwrap();
            let result = background_command_with(
                BackgroundAction::Graceful { stop: true },
                true,
                Some(true),
                || -> Result<(PathBuf, String), String> {
                    Ok((root.path().to_path_buf(), "tray-boundary".into()))
                },
                |name| {
                    assert!(name.ends_with("tray-boundary"), "{name}");
                    Ok("pipe-handle")
                },
                |_| Some(remote_pid),
                |pid, wait| {
                    assert_eq!(pid, remote_pid);
                    assert!(wait);
                    Some("peer-handle")
                },
                |pipe, envelope, timeout| {
                    assert_eq!(pipe, "pipe-handle");
                    assert_eq!(timeout, QUERY_TIMEOUT);
                    assert_eq!(envelope["request"]["command"], "broker-stop");
                    assert!(envelope["diagnostic"]["operation_id"].is_string());
                    Ok(json!({"ok":true,"running":true,"stopping":true}))
                },
                |_| -> Result<(), String> { panic!("远端进程不得等待本宿主") },
                |peer, millis| {
                    assert_eq!(*peer, "peer-handle");
                    assert_eq!(millis, 5_000);
                    assert!(marker.exists(), "等待进程退出前必须已记录停止意图");
                    wait_result
                },
            );
            if expected_ok {
                let response = result.expect("进程退出后托盘停止应成功");
                assert_eq!(response["running"], false);
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("仍在收尾"), "{error}");
            }
            assert!(marker.exists(), "停止意图在等待前后均保留");
        }
    }
}
