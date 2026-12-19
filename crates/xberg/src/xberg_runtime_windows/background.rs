use super::client::{connect, exchange, log_response, pipe_server_pid};
use super::{ProcessIdToSessionId, QUERY_TIMEOUT};
use jchtools_foundation::{logging, xberg_settings};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::OpenOptions;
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
    identity_for(&xberg_settings::state_dir()?)
}

fn identity_for(root: &Path) -> Result<String, String> {
    let mut session = 0;
    // SAFETY: 当前进程 ID 与有效可写 session 指针。
    let pid = unsafe { GetCurrentProcessId() };
    // SAFETY: session 指针有效，pid 为当前进程。
    let ok = unsafe { ProcessIdToSessionId(pid, &raw mut session) };
    if ok == 0 {
        return Err("无法查询 Windows 登录会话".into());
    }
    let digest = Sha256::digest(format!("{}:{session}", root.display()).as_bytes());
    Ok(hex::encode(digest))
}

pub(super) fn pipe_name() -> Result<String, String> {
    Ok(pipe_for(&identity()?))
}

fn pipe_for(id: &str) -> String {
    format!(r"\\.\pipe\jchtools-xberg-{id}")
}

fn stopped_marker() -> Result<PathBuf, String> {
    let root = xberg_settings::state_dir()?;
    Ok(marker_for(&root, &identity_for(&root)?))
}

fn marker_for(root: &Path, id: &str) -> PathBuf {
    root.join(format!("background-stopped-{id}"))
}
pub(crate) fn resume_background() -> Result<(), String> {
    let span = logging::operation_span("xberg_runtime", "background_resume");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::info!(
        event = "xberg_background_resume_started",
        "开始恢复后台自动启动状态"
    );
    let result = (|| match std::fs::remove_file(stopped_marker()?) {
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
    if stopped_marker()?.exists() {
        Err("后台已从托盘退出；重新打开秒启工具箱后自动启动".into())
    } else {
        Ok(())
    }
}
pub(crate) fn background_control(stop: bool) -> Result<Value, String> {
    background_command(if stop { "broker-stop" } else { "broker-state" }, false)
}
pub(crate) fn background_control_for_update(stop: bool) -> Result<(), String> {
    if super::server::hosted_ownership() == Some(false) {
        return Ok(()); // 本宿主未拥有引擎，不探测或停止其他安装的引擎。
    }
    let pipe = match OpenOptions::new().read(true).write(true).open(pipe_name()?) {
        Ok(pipe) => pipe,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if stop {
                mark_background_stopped()
            } else {
                Ok(())
            };
        }
        Err(error) => return Err(format!("无法确认共享后台是否空闲：{error}")),
    };
    let server_pid = pipe_server_pid(&pipe);
    let peer = server_pid
        .and_then(|pid| maintenance_peer(pid, stop))
        .ok_or("无法确认共享后台属于本安装；未停止后台")?;
    let command = if stop {
        "broker-update-stop"
    } else {
        "broker-update-state"
    };
    let response = exchange(
        pipe,
        &json!({"request":{"id":"update-maintenance","command":command}}),
        Duration::from_secs(3),
    )?;
    let response = super::checked(response)?;
    if stop {
        if response["stopping"] != true {
            return Err("共享后台没有确认退出".into());
        }
        mark_background_stopped()?;
        if server_pid == Some(std::process::id()) {
            super::server::wait_for_hosted_stop(Duration::from_secs(4))?;
        } else {
            // SAFETY: 已验证映像的同一进程句柄仍由 peer 持有，且具有 SYNCHRONIZE。
            if unsafe { WaitForSingleObject(peer.as_raw_handle(), 4_000) } != WAIT_OBJECT_0 {
                return Err("共享后台尚未退出；请稍后重试安装".into());
            }
        }
    }
    Ok(())
}

/// 校验管道另一端属于同一安装；两个随包的 EXE 均可作为代理宿主。
pub(super) fn maintenance_peer(pid: u32, wait: bool) -> Option<OwnedHandle> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | if wait { SYNCHRONIZE } else { 0 };
    // SAFETY: 参数为按值传递的权限与进程 ID，不请求终止权限。
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: 唯一拥有成功打开的非空句柄，离开作用域时由 OwnedHandle 释放。
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut path = vec![0; 32_768];
    let mut len = 32_768;
    // SAFETY: raw 仍由 handle 持有，两个输出缓冲均可写且长度匹配。
    if unsafe { QueryFullProcessImageNameW(raw, 0, path.as_mut_ptr(), &raw mut len) } == 0 {
        return None;
    }
    let peer = std::fs::canonicalize(OsString::from_wide(&path[..len as usize])).ok()?;
    let install = xberg_settings::application_directory().ok()?;
    let binary = peer.file_name()?;
    (jchtools_foundation::process_identity::same_user_session(&handle).ok()?
        && peer.parent() == Some(install.as_path())
        && (binary.eq_ignore_ascii_case("JchTools.exe")
            || binary.eq_ignore_ascii_case("snap-ocr-worker.exe")))
    .then_some(handle)
}

pub(crate) fn force_background_exit() -> Result<Value, String> {
    background_command("broker-force-stop", false)
}

pub(crate) fn tray_background_control(stop: bool) -> Result<Value, String> {
    background_command(if stop { "broker-stop" } else { "broker-state" }, true)
}

pub(crate) fn tray_force_background_exit() -> Result<Value, String> {
    background_command("broker-force-stop", true)
}
pub(crate) fn activate_bundled_runtime(root: &Path, preserve_media: bool) -> Result<(), String> {
    let root =
        std::fs::canonicalize(root).map_err(|error| format!("随包 Xberg 目录不可读：{error}"))?;
    let timeout = Duration::from_secs(60);
    let pipe = connect(true, Instant::now() + timeout)?;
    let operation_id = logging::new_operation_id();
    let response = exchange(
        pipe,
        &json!({
            "runtime_dir": root,
            "request": {"id": operation_id, "command": "broker-activate-bundled", "preserve_media": preserve_media},
            "diagnostic": {"operation_id": operation_id, "caller_pid": std::process::id()}
        }),
        timeout,
    )?;
    super::checked(response).map(|_| ())
}

fn background_command(command: &str, tray: bool) -> Result<Value, String> {
    if tray && super::server::hosted_ownership() == Some(false) {
        return Ok(json!({"ok":true,"running":false,"active":0}));
    }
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
        let root = xberg_settings::state_dir_unlogged()?;
        let id = identity_for(&root)?;
        let pipe = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_for(&id))
        {
            Ok(pipe) => pipe,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 代理在创建管道前已取得独占锁；此时不能把尚未就绪误报成已退出。
                let _idle = if tray {
                    let path = root.join(format!("xberg-{id}.lock"));
                    match OpenOptions::new().read(true).write(true).open(path) {
                        Ok(lock) => {
                            fs2::FileExt::try_lock_exclusive(&lock)
                                .map_err(|_| "共享代理正在启动或收尾，请稍后重试")?;
                            Some(lock)
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => return Err(format!("无法确认共享代理状态：{e}")),
                    }
                } else {
                    None
                };
                let response = json!({"ok":true,"running":false,"active":0});
                if command != "broker-state" {
                    stage = "stopped_marker";
                    write_stopped_marker(&marker_for(&root, &id))?;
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
        let server_pid = pipe_server_pid(&pipe);
        let peer = if tray {
            Some(
                server_pid
                    .and_then(|pid| maintenance_peer(pid, true))
                    .ok_or("无法确认共享引擎属于本安装，未停止")?,
            )
        } else {
            None
        };
        stage = "exchange";
        let mut response = exchange(
            pipe,
            &json!({"request":{"id":"background-control", "command":command},"diagnostic":{"operation_id":operation_id,"caller_pid":std::process::id()}}),
            QUERY_TIMEOUT,
        )?;
        // 只有代理确认接受停止（或已明确不在运行）后才阻止后续自动拉起。
        // 拒绝、协议错误和 IPC 失败都保留当前后台状态，避免一次失败的退出请求
        // 把仍在运行的服务永久标成 stopped。
        if should_mark_background_stopped(command, &response) {
            stage = "stopped_marker";
            write_stopped_marker(&marker_for(&root, &id))?;
            if let Some(process) = peer {
                stage = "wait_broker";
                if server_pid == Some(std::process::id()) {
                    super::server::wait_for_hosted_stop(Duration::from_secs(5))?;
                } else {
                    // SAFETY: 同一管道对端已核验安装目录、用户及会话，并持有同步权限。
                    if unsafe { WaitForSingleObject(process.as_raw_handle(), 5_000) }
                        != WAIT_OBJECT_0
                    {
                        return Err("共享代理仍在收尾，请稍后重试".into());
                    }
                }
                response["running"] = Value::Bool(false);
            }
        }
        Ok(response)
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

pub(super) fn should_mark_background_stopped(command: &str, response: &Value) -> bool {
    command != "broker-state"
        && response["ok"] == true
        && (response["stopping"] == true || response["running"] == false)
}

fn mark_background_stopped() -> Result<(), String> {
    write_stopped_marker(&stopped_marker()?)
}

fn write_stopped_marker(marker: &Path) -> Result<(), String> {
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
