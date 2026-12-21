use super::*;

const ATTEMPT: &str = "installer.attempt";

#[derive(Serialize, Deserialize)]
struct Attempt {
    id: Uuid,
    package: PathBuf,
}

fn read_attempt(dir: &Path) -> Option<Attempt> {
    let text = fs::read_to_string(dir.join(ATTEMPT)).ok()?;
    if let Ok(attempt) = serde_json::from_str::<Attempt>(&text) {
        return Some(attempt);
    }
    // 旧客户端只记录编号；其交接目录中保存的是原外层安装器路径。
    let id = Uuid::parse_str(text.trim()).ok()?;
    #[derive(Deserialize)]
    struct LegacyIntent { installer: PathBuf }
    let package = fs::read(dir.join(format!("handoff-{}", id.simple())).join("intent.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<LegacyIntent>(&bytes).ok())
        .and_then(|intent| intent.installer.file_name().map(PathBuf::from))
        .unwrap_or_default();
    Some(Attempt { id, package })
}

/// 仅在持有共享缓存锁时观察和结算。回执不是进程退出信号，退出也不是成功证明。
pub(super) fn unresolved(dir: &Path) -> bool {
    #[cfg(windows)]
    let running = process::running;
    #[cfg(not(windows))]
    let running = |_: &Path| Ok(false);
    settle(dir, running)
}

pub(super) fn settle(dir: &Path, running: impl FnOnce(&Path) -> io::Result<bool>) -> bool {
    let Some(attempt) = read_attempt(dir) else { return false };
    let operation_id = attempt.id.simple();
    if attempt.package.file_name().is_some_and(|name| name == attempt.package.as_os_str()) {
        match running(&dir.join(&attempt.package)) {
            Ok(true) => return true,
            Ok(false) => (),
            Err(error) => {
                // 检查失败不是进程仍存活的证据。已有向导还会以本会话的互斥量拒绝重复执行。
                tracing::warn!(event = "update_installer_probe_failed", %operation_id, %error,
                    disposition = "defer_to_installer_mutex");
            }
        }
    }

    let receipt = dir.join(format!("installer-{operation_id}.result"));
    if let Some(result) = terminal_receipt(&receipt) {
        // 先保留原始回执再记录；落位失败不丢原件，也不阻止用户重新安装。
        if fs::rename(receipt, dir.join(format!("installer-{operation_id}.outcome"))).is_err() {
            return false;
        }
        tracing::info!(event = "update_installer_outcome", %operation_id, result,
            disposition = "receipt_archived");
    } else if !dir.join(format!("installer-{operation_id}.outcome")).is_file() {
        tracing::info!(event = "update_installer_unconfirmed", %operation_id,
            stage = "exit", reason = "no_terminal_receipt", disposition = "retain_package");
    }
    clear_attempt(dir, operation_id);
    false
}

fn clear_attempt(dir: &Path, operation_id: impl std::fmt::Display) {
    if let Err(error) = fs::remove_file(dir.join(ATTEMPT)) {
        tracing::warn!(event = "update_installer_tracking_cleanup_failed", %operation_id, %error);
    } else if let Err(reason) = record(dir, &Status::Idle) {
        log_update_failure("install", "clear_installing", &reason);
    }
}

fn terminal_receipt(receipt: &Path) -> Option<&'static str> {
    use io::Read as _;
    let meta = fs::symlink_metadata(receipt).ok()?;
    if !meta.is_file() || is_link(&meta) || meta.len() > 64 {
        return None;
    }
    let mut file = File::open(receipt).ok()?;
    let mut buffer = [0; 64];
    let bytes = &mut buffer[..usize::try_from(meta.len()).ok()?];
    file.read_exact(bytes).ok()?;
    if file.read(&mut [0]).ok()? != 0 {
        return None;
    }
    Some(match &*bytes {
        b"completed" => "completed",
        b"cancelled" => "cancelled",
        b"closed" => "closed",
        b"disk_full" => "disk_full",
        // 已发布安装包仍可使用。历史代码仅作内部诊断，绝不反馈到界面。
        b"not_started" => "not_started",
        b"policy_rejected" => "policy_rejected",
        b"install_root_mismatch" => "install_root_mismatch",
        b"install_directory_denied" => "install_directory_denied",
        b"maintenance_failed" => "maintenance_failed",
        b"cli_preparation_failed" => "cli_preparation_failed",
        b"program_directory_failed" => "program_directory_failed",
        b"prepared_but_incomplete" => "prepared_but_incomplete",
        b"install_incomplete" => "install_incomplete",
        b"postinstall_incomplete" => "postinstall_incomplete",
        _ => return None,
    })
}

#[cfg(any(windows, test))]
pub(super) fn launch(
    dir: &Path,
    version: &str,
    id: Uuid,
    running: impl FnOnce(&Path) -> io::Result<bool>,
    spawn: impl FnOnce(&Path, [&str; 2]) -> io::Result<u32>,
) -> Result<(), String> {
    let operation_id = id.simple().to_string();
    let _entered = jchtools_foundation::logging::operation_span_with_id("app_update", "install", &operation_id).entered();
    tracing::info!(event = "update_install_requested", version);
    #[cfg(windows)]
    let _pins = dir.ancestors().take(3).map(pin).collect::<Result<Vec<_>, _>>()
        .inspect_err(|reason| log_update_failure("install", "pin_cache", reason))?;
    let _guard = lock(dir).and_then(|guard| guard.ok_or_else(|| "更新缓存正被使用".into()))
        .inspect_err(|reason| log_update_failure("install", "acquire_install_lock", reason))?;
    if settle(dir, running) {
        tracing::info!(event = "update_installer_already_running");
        return Err("安装器仍在运行".into());
    }
    let (package, _verified_file) = transfer::verified(dir, version)
        .inspect_err(|reason| log_update_failure("install", "verify_installer", reason))?;
    record(dir, &Status::Installing)
        .inspect_err(|reason| log_update_failure("install", "persist_installing", reason))?;
    let attempt = Attempt { id, package: package.file_name().ok_or("缺少安装包文件名")?.into() };
    let bytes = serde_json::to_vec(&attempt).map_err(io_error)?;
    // 启动前记录确切映像。即使发起窗口退出，下一次仍能从系统核实安装器是否在运行。
    store(dir, ATTEMPT, &bytes)
        .inspect_err(|reason| log_update_failure("install", "persist_launch_intent", reason))?;
    tracing::info!(event = "update_installer_spawn_requested", installer = %package.display());
    let diagnostic = format!("/JchUpdateDiagnostic={operation_id}");
    match spawn(&package, ["/JchUpdate", &diagnostic]) {
        Ok(pid) => {
            tracing::info!(event = "update_installer_launched", launcher_pid = pid);
            Ok(())
        }
        Err(error) => {
            tracing::warn!(event = "update_installer_not_started", %error, disposition = "retain_package");
            // 没有暂停接单或停止任务，无需重启后台；下次必须由用户重新点击。
            clear_attempt(dir, &operation_id);
            Err(io_error(error))
        }
    }
}

#[cfg(windows)]
pub fn install(version: &str) -> Result<(), String> {
    let dir = directory().inspect_err(|reason| log_update_failure("install", "cache_directory", reason))?;
    launch(&dir, version, Uuid::new_v4(), process::running, |package, args| {
        std::process::Command::new(package).args(args).spawn().map(|child| child.id())
    })
}

#[cfg(not(windows))]
pub fn install(_: &str) -> Result<(), String> {
    Err("当前平台不支持自动安装".into())
}

#[cfg(windows)]
mod process {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::os::windows::{ffi::OsStringExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS},
            Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };

    pub(super) fn running(package: &Path) -> io::Result<bool> {
        let Some(name) = package.file_name().and_then(OsStr::to_str) else { return Ok(false) };
        // SAFETY: 创建只读进程快照，成功时由 OwnedHandle 关闭。
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()) }
        // SAFETY: 此处接管唯一的有效句柄。
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: Microsoft 要求先初始化结构体并设置大小。
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = u32::try_from(std::mem::size_of_val(&entry)).map_err(io::Error::other)?;
        let mut next: unsafe extern "system" fn(HANDLE, *mut PROCESSENTRY32W) -> i32 = Process32FirstW;
        let mut unknown = None;
        loop {
            // SAFETY: 条目大小已设置，快照及输出缓冲区在调用期间有效。
            if unsafe { next(snapshot.as_raw_handle(), &raw mut entry) } == 0 {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
                    unknown.map_or(Ok(false), Err)
                } else {
                    Err(error)
                };
            }
            next = Process32NextW;
            // 缓存安装包文件名由 ASCII 正式版本和摘要组成，无需为其它进程分配路径。
            if entry.szExeFile.get(name.len()) != Some(&0)
                || !entry.szExeFile.iter().zip(name.bytes()).all(|(&wide, ascii)| {
                    u8::try_from(wide).is_ok_and(|byte| byte.eq_ignore_ascii_case(&ascii))
                })
            {
                continue;
            }
            match image(entry.th32ProcessID) {
                Ok(path) if path.as_path() == package || path.canonicalize().ok()
                    .is_some_and(|actual| package.canonicalize().is_ok_and(|expected| actual == expected)) => return Ok(true),
                Ok(_) => (), // 同名但不是本安装缓存中的可执行文件。
                Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER.cast_signed()) => (),
                Err(error) => unknown = Some(error),
            }
        }
    }

    fn image(pid: u32) -> io::Result<PathBuf> {
        // SAFETY: 仅获取映像查询权限，不具备终止权限。
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() { return Err(io::Error::last_os_error()) }
        // SAFETY: 成功打开的句柄只交给一个所有者。
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        const MAX_PATH: u32 = 32_768;
        let mut path = vec![0_u16; MAX_PATH as usize];
        let mut len = MAX_PATH;
        // SAFETY: 句柄及声明长度的输出缓冲区均有效。
        if unsafe { QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &raw mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OsString::from_wide(&path[..len as usize]).into())
    }
}
