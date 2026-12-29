use super::*;
#[cfg(any(windows, test))]
use std::time::Duration;

const ATTEMPT: &str = "installer.attempt";
/// 收尾中的更新锁、扫描或并发读取造成的短暂占用：有限次数退避等待。
#[cfg(any(windows, test))]
const RETRY_ATTEMPTS: u32 = 20;
#[cfg(any(windows, test))]
const RETRY_INITIAL: Duration = Duration::from_millis(50);
#[cfg(any(windows, test))]
const RETRY_MAX: Duration = Duration::from_secs(4);
/// 启动成功不等于向导可见：有界等待安装器进程实际显示窗口。
#[cfg(any(windows, test))]
const WIZARD_ATTEMPTS: u32 = 300;
#[cfg(any(windows, test))]
const WIZARD_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct InstallWait(PathBuf);

impl InstallWait {
    pub(super) fn begin(dir: &Path, marker: &str) -> io::Result<Self> {
        let path = dir.join(marker);
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?
            .set_modified(std::time::SystemTime::now())
            .inspect_err(
                |error| tracing::warn!(event = "update_wait_refresh_failed", marker, %error),
            )?;
        Ok(Self(path))
    }
}

impl Drop for InstallWait {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(any(windows, test))]
fn retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(3);
    RETRY_INITIAL
        .saturating_mul(1 << shift)
        .min(RETRY_MAX)
}

#[cfg(any(windows, test))]
enum Retry<T> {
    Ready(T),
    Transient(String),
    Permanent(String),
}

#[cfg(any(windows, test))]
fn retry_transient<T>(
    stage: &'static str,
    mut action: impl FnMut() -> Retry<T>,
    sleep: &mut impl FnMut(Duration),
) -> Result<T, String> {
    let mut attempt = 1;
    loop {
        match action() {
            Retry::Ready(value) => {
                if attempt > 1 {
                    tracing::info!(
                        event = "update_installer_retry_recovered",
                        stage,
                        attempts = attempt,
                        "短暂占用已解除"
                    );
                }
                return Ok(value);
            }
            Retry::Permanent(error) => return Err(error),
            Retry::Transient(error) if attempt < RETRY_ATTEMPTS => {
                let delay = retry_delay(attempt);
                tracing::warn!(
                    event = "update_installer_retry_wait",
                    stage,
                    attempt,
                    wait_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    %error,
                    "更新缓存短暂占用，等待后重试"
                );
                sleep(delay);
                attempt += 1;
            }
            Retry::Transient(error) => {
                tracing::warn!(
                    event = "update_installer_retry_exhausted",
                    stage,
                    attempts = attempt,
                    %error,
                    "短暂占用等待超时"
                );
                return Err(error);
            }
        }
    }
}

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
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                // 不能确认原进程是否存在时，保留此次尝试与回执。
                tracing::warn!(event = "update_installer_probe_failed", %operation_id, %error,
                    disposition = "retain_pending_attempt");
                return true;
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
) -> Result<u32, String> {
    launch_with(dir, version, id, running, spawn, std::thread::sleep)
}

#[cfg(any(windows, test))]
pub(super) fn launch_with(
    dir: &Path,
    version: &str,
    id: Uuid,
    running: impl FnOnce(&Path) -> io::Result<bool>,
    spawn: impl FnOnce(&Path, [&str; 2]) -> io::Result<u32>,
    mut sleep: impl FnMut(Duration),
) -> Result<u32, String> {
    let operation_id = id.simple().to_string();
    let _entered = jchtools_foundation::logging::operation_span_with_id("app_update", "install", &operation_id).entered();
    tracing::info!(event = "update_install_requested", version);
    #[cfg(windows)]
    let _pins = dir.ancestors().take(3).map(pin).collect::<Result<Vec<_>, _>>()
        .inspect_err(|reason| log_update_failure("install", "pin_cache", reason))?;
    // 在途自动检查在安全点看到该标记后会尽快结束并释放更新锁。
    let _install_wait = InstallWait::begin(dir, super::INSTALL_WAIT).ok();
    let _guard = retry_transient(
        "acquire_install_lock",
        || match lock(dir) {
            Ok(Some(guard)) => Retry::Ready(guard),
            Ok(None) => Retry::Transient("更新缓存正被使用".into()),
            Err(error) => Retry::Permanent(error),
        },
        &mut sleep,
    )
    .inspect_err(|reason| log_update_failure("install", "acquire_install_lock", reason))?;
    if settle(dir, running) {
        tracing::info!(event = "update_installer_already_running");
        return Err("安装器仍在运行".into());
    }
    // 每次重试都重新打开并校验版本、大小和 SHA-256，不沿用上一次失败前的判断。
    let (package, _verified_file) = retry_transient(
        "verify_installer",
        || match transfer::verified(dir, version) {
            Ok(value) => Retry::Ready(value),
            Err(error) if error.transient => Retry::Transient(error.message),
            Err(error) => Retry::Permanent(error.message),
        },
        &mut sleep,
    )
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
            Ok(pid)
        }
        Err(error) => {
            tracing::warn!(
                event = "update_installer_not_started",
                stage = "spawn_installer",
                installer = %package.display(),
                error_code = error.raw_os_error(),
                %error,
                disposition = "retain_package"
            );
            // 没有暂停接单或停止任务，无需重启后台；下次必须由用户重新点击。
            clear_attempt(dir, &operation_id);
            Err(error.to_string())
        }
    }
}

/// 短暂共享冲突有限等待；权限等其他失败不重试。
#[cfg(any(windows, test))]
fn spawn_with_retries(
    package: &Path,
    args: [&str; 2],
    mut spawn: impl FnMut(&Path, [&str; 2]) -> io::Result<u32>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<u32> {
    let mut attempt = 1;
    loop {
        match spawn(package, args) {
            Ok(pid) => {
                if attempt > 1 {
                    tracing::info!(
                        event = "update_installer_retry_recovered",
                        stage = "spawn_installer",
                        attempts = attempt,
                        launcher_pid = pid,
                        "安装器短暂占用已解除"
                    );
                }
                return Ok(pid);
            }
            Err(error) if transfer::sharing_conflict(&error) && attempt < RETRY_ATTEMPTS => {
                let delay = retry_delay(attempt);
                tracing::warn!(
                    event = "update_installer_retry_wait",
                    stage = "spawn_installer",
                    attempt,
                    wait_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    error_type = ?error.kind(),
                    error_code = error.raw_os_error(),
                    "安装器文件被短暂占用，等待后重试"
                );
                sleep(delay);
                attempt += 1;
            }
            Err(error) => {
                if transfer::sharing_conflict(&error) {
                    tracing::warn!(
                        event = "update_installer_retry_exhausted",
                        stage = "spawn_installer",
                        attempts = attempt,
                        error_type = ?error.kind(),
                        error_code = error.raw_os_error(),
                        "安装器文件占用等待超时"
                    );
                }
                return Err(error);
            }
        }
    }
}

/// 独立确认安装器向导窗口，调用时已释放更新锁；超时和提前退出都视为未确认。
#[cfg(any(windows, test))]
fn confirm(
    pid: u32,
    mut visible: impl FnMut(u32) -> io::Result<bool>,
    mut alive: impl FnMut(u32) -> io::Result<bool>,
    mut sleep: impl FnMut(Duration),
) -> bool {
    let mut probe_reported = false;
    for attempt in 1..=WIZARD_ATTEMPTS {
        match visible(pid) {
            Ok(true) => {
                tracing::info!(
                    event = "update_installer_wizard_visible",
                    launcher_pid = pid,
                    attempts = attempt
                );
                return true;
            }
            Ok(false) => (),
            Err(error) => {
                if !probe_reported {
                    probe_reported = true;
                    tracing::warn!(
                        event = "update_installer_window_probe_failed",
                        launcher_pid = pid,
                        stage = "visible_window",
                        error_type = ?error.kind(),
                        error_code = error.raw_os_error()
                    );
                }
            }
        }
        match alive(pid) {
            Ok(true) => (),
            Ok(false) => {
                tracing::warn!(
                    event = "update_installer_exited_before_wizard",
                    launcher_pid = pid,
                    attempts = attempt,
                    disposition = "retain_install_entry",
                    "安装器在向导显示前退出"
                );
                return false;
            }
            Err(error) => {
                if !probe_reported {
                    probe_reported = true;
                    tracing::warn!(
                        event = "update_installer_window_probe_failed",
                        launcher_pid = pid,
                        stage = "process_alive",
                        error_type = ?error.kind(),
                        error_code = error.raw_os_error()
                    );
                }
            }
        }
        if attempt < WIZARD_ATTEMPTS {
            sleep(WIZARD_INTERVAL);
        }
    }
    tracing::warn!(
        event = "update_installer_wizard_unconfirmed",
        launcher_pid = pid,
        attempts = WIZARD_ATTEMPTS,
        reason = "timeout",
        disposition = "retain_install_entry"
    );
    false
}

#[cfg(windows)]
fn command(package: &Path, args: [&str; 2], detached: bool) -> io::Result<u32> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut command = Command::new(package);
    // 安装向导不使用标准流，不能复制常驻后台已经关闭的管道句柄。
    command.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if detached {
        // 后台自身位于关闭即终止的作业；脱离后停止后台不会连带结束安装向导。
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB);
    }
    tracing::info!(event = "update_installer_create_process", detached, stdio = "null");
    command.spawn().map(|child| child.id())
}

#[cfg(windows)]
fn install_with(version: &str, detached: bool, on_launch: impl FnOnce()) -> Result<(), String> {
    let dir = directory().inspect_err(|reason| log_update_failure("install", "cache_directory", reason))?;
    let mut on_launch = Some(on_launch);
    launch_and_confirm(
        &dir,
        version,
        process::running,
        |package, args| {
            let result = command(package, args, detached);
            if result.is_ok() {
                if let Some(on_launch) = on_launch.take() {
                    on_launch();
                }
            }
            result
        },
        process::visible_window,
        process::alive,
        std::thread::sleep,
    )
}

#[cfg(any(windows, test))]
fn launch_and_confirm(
    dir: &Path,
    version: &str,
    running: impl FnOnce(&Path) -> io::Result<bool>,
    spawn: impl FnMut(&Path, [&str; 2]) -> io::Result<u32>,
    visible: impl FnMut(u32) -> io::Result<bool>,
    alive: impl FnMut(u32) -> io::Result<bool>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    let id = Uuid::new_v4();
    let operation_id = id.simple().to_string();
    let pid = launch(dir, version, id, running, |package, args| {
        spawn_with_retries(package, args, spawn, &mut sleep)
    })?;
    let _entered = jchtools_foundation::logging::operation_span_with_id("app_update", "install_confirm", &operation_id).entered();
    if confirm(pid, visible, alive, sleep) {
        Ok(())
    } else {
        Err("未确认安装向导已显示，可重新点击安装".into())
    }
}

#[cfg(windows)]
pub fn install(version: &str) -> Result<(), String> {
    install_with(version, false, || ())
}

/// 常驻后台位于关闭即终止的作业中，必须用脱离作业的方式启动安装器。
#[cfg(windows)]
pub fn install_detached(version: &str, on_launch: impl FnOnce()) -> Result<(), String> {
    install_with(version, true, on_launch)
}

#[cfg(not(windows))]
pub fn install(_: &str) -> Result<(), String> {
    Err("当前平台不支持自动安装".into())
}

#[cfg(not(windows))]
pub fn install_detached(_: &str, _: impl FnOnce()) -> Result<(), String> {
    Err("当前平台不支持自动安装".into())
}

#[cfg(windows)]
mod process {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::os::windows::{ffi::OsStringExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}};
    use windows_sys::{
        core::BOOL,
        Win32::{
            Foundation::{
                ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, HANDLE, HWND, INVALID_HANDLE_VALUE,
                LPARAM, STILL_ACTIVE,
            },
            System::{
                Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS},
                Threading::{
                    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW,
                    PROCESS_QUERY_LIMITED_INFORMATION,
                },
            },
            UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
        },
    };

    pub(super) fn running(package: &Path) -> io::Result<bool> {
        let Some(name) = package.file_name().and_then(OsStr::to_str) else { return Ok(false) };
        // SAFETY: 创建只读进程快照，成功时由 OwnedHandle 关闭。
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()) }
        // SAFETY: 此处接管唯一的有效句柄。
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut next: unsafe extern "system" fn(HANDLE, *mut PROCESSENTRY32W) -> i32 = Process32FirstW;
        matches_installer(package, name, |entry| {
            // SAFETY: 条目大小已设置，快照及输出缓冲区在调用期间有效。
            if unsafe { next(snapshot.as_raw_handle(), entry) } == 0 {
                return Err(io::Error::last_os_error());
            }
            next = Process32NextW;
            Ok(())
        }, image)
    }

    fn matches_installer(
        package: &Path,
        name: &str,
        mut next: impl FnMut(&mut PROCESSENTRY32W) -> io::Result<()>,
        mut image: impl FnMut(u32) -> io::Result<PathBuf>,
    ) -> io::Result<bool> {
        // SAFETY: Microsoft 要求先初始化结构体并设置大小。
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = u32::try_from(std::mem::size_of_val(&entry)).map_err(io::Error::other)?;
        let mut unknown = None;
        loop {
            if let Err(error) = next(&mut entry) {
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
                    unknown.map_or(Ok(false), Err)
                } else {
                    Err(error)
                };
            }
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
                Err(error) if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(ERROR_INVALID_PARAMETER.cast_signed()) => (),
                Err(error) => unknown = Some(error),
            }
        }
    }

    #[test]
    fn only_the_cached_installer_blocks_a_second_launch() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let package = tmp.path().join("setup.exe");
        let other = tmp.path().join("other").join("setup.exe");
        fs::create_dir(tmp.path().join("other"))?;
        fs::write(&package, b"installer")?;
        fs::write(&other, b"other")?;
        let probe = |ids: &[u32], end: i32| {
            let mut entries = ids.iter();
            matches_installer(
                &package,
                "setup.exe",
                |entry| {
                    let &pid = entries.next().ok_or_else(|| io::Error::from_raw_os_error(end))?;
                    entry.th32ProcessID = pid;
                    let name = if pid == 1 { "other.exe" } else { "SETUP.EXE" };
                    for (slot, ch) in entry.szExeFile.iter_mut().zip(name.encode_utf16().chain([0])) {
                        *slot = ch;
                    }
                    Ok(())
                },
                |pid| match pid {
                    2 => Ok(other.clone()),
                    3 => Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER.cast_signed())),
                    4 => Err(io::Error::from_raw_os_error(5)),
                    5 => Ok(package.clone()),
                    _ => panic!("不同名称的进程不应查询映像"),
                },
            )
        };
        let end = ERROR_NO_MORE_FILES.cast_signed();
        assert!(!probe(&[1, 2, 3], end)?);
        assert_eq!(probe(&[4, 2], end).unwrap_err().raw_os_error(), Some(5));
        assert!(probe(&[4, 5], end)?);
        assert_eq!(probe(&[2], 6).unwrap_err().raw_os_error(), Some(6));
        Ok(())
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

    /// 启动成功但向导可能因互斥量冲突或对话框创建失败立即退出。
    pub(super) fn alive(pid: u32) -> io::Result<bool> {
        // SAFETY: 仅查询受限信息，不请求终止权限。
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER.cast_signed()) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        // SAFETY: 成功打开的句柄只交给一个所有者。
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut code = 0_u32;
        // SAFETY: 句柄及输出缓冲区均有效。
        if unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(code == u32::try_from(STILL_ACTIVE).unwrap_or(u32::MAX))
    }

    /// 仅统计属于该安装器进程的可见顶层窗口；归还向导的真实界面才算启动成功。
    pub(super) fn visible_window(pid: u32) -> io::Result<bool> {
        struct Search {
            pid: u32,
            found: bool,
        }
        unsafe extern "system" fn collect(window: HWND, param: LPARAM) -> BOOL {
            // SAFETY: param 指向本次调用栈上的 Search，EnumWindows 同步回调期间有效。
            let search = unsafe { &mut *(param as *mut Search) };
            let mut owner = 0_u32;
            // SAFETY: 窗口句柄由系统传入，输出缓冲区有效。
            unsafe { GetWindowThreadProcessId(window, &raw mut owner) };
            // SAFETY: 窗口句柄有效，可见性查询无副作用。
            if owner == search.pid && unsafe { IsWindowVisible(window) } != 0 {
                search.found = true;
                return 0;
            }
            1
        }
        let mut search = Search { pid, found: false };
        // SAFETY: 回调与参数在同步枚举期间有效。
        let completed = unsafe { EnumWindows(Some(collect), std::ptr::from_mut(&mut search) as LPARAM) };
        if completed == 0 && !search.found {
            let error = io::Error::last_os_error();
            if error.raw_os_error().is_some_and(|code| code != 0) {
                return Err(error);
            }
        }
        Ok(search.found)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::capture_events;
    use super::*;
    use std::cell::RefCell;

    fn package(dir: &Path, version: &str) -> PathBuf {
        transfer::cache_fixture(dir, version, b"verified installer")
    }

    #[test]
    fn launch_waits_for_the_update_lock_to_finish_and_then_spawns() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let package = package(dir, version);
        let id = Uuid::new_v4();
        let expected_diagnostic = format!("/JchUpdateDiagnostic={}", id.simple());
        let holder = RefCell::new(Some(lock(dir)?.ok_or("未取得更新锁")?));
        let mut waits = 0_u32;
        let (result, events) = capture_events(|| {
            launch_with(
                dir,
                version,
                id,
                |_| Ok(false),
                |spawned, args| {
                    assert_eq!(spawned, package.as_path());
                    assert_eq!(args[0], "/JchUpdate");
                    assert_eq!(args[1], expected_diagnostic.as_str());
                    Ok(4242)
                },
                |_| {
                    waits += 1;
                    holder.borrow_mut().take();
                },
            )
        });
        assert_eq!(result, Ok(4242));
        assert_eq!(waits, 1, "锁释放后应立即继续，无需耗尽等待");
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_wait")
                && event.contains("stage=acquire_install_lock")
                && event.contains("attempt=1")),
            "必须记录锁等待次数与阶段：{events:?}"
        );
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_recovered")
                && event.contains("stage=acquire_install_lock")
                && event.contains("attempts=2")),
            "必须记录等待后恢复：{events:?}"
        );
        assert_eq!(shared_status(dir), Status::Installing);
        assert!(dir.join(ATTEMPT).is_file());
        Ok(())
    }

    #[test]
    fn launch_gives_up_after_bounded_lock_wait_and_keeps_package() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let package = package(dir, version);
        let guard = lock(dir)?.ok_or("未取得更新锁")?;
        let mut waits = 0_u32;
        let (result, events) = capture_events(|| {
            launch_with(
                dir,
                version,
                Uuid::new_v4(),
                |_| Ok(false),
                |_, _| panic!("锁被占用时不得启动安装器"),
                |_| waits += 1,
            )
        });
        drop(guard);
        assert_eq!(result.unwrap_err(), "更新缓存正被使用");
        assert_eq!(waits, RETRY_ATTEMPTS - 1);
        assert!(!dir.join(ATTEMPT).exists());
        assert!(package.is_file(), "等待失败不得删除已验证安装包");
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_exhausted")
                && event.contains("stage=acquire_install_lock")
                && event.contains(&format!("attempts={RETRY_ATTEMPTS}"))),
            "必须记录等待超时：{events:?}"
        );
        assert!(
            events.iter().any(|event| event.contains("event=app_update_failed")
                && event.contains("stage=acquire_install_lock")),
            "最终失败必须可定位阶段：{events:?}"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn launch_waits_for_brief_package_conflict_and_keeps_spawn_readable() -> Result<(), String> {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let package = package(dir, version);
        let holding = RefCell::new(Some(
            OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&package)
                .map_err(io_error)?,
        ));
        let mut waits = 0_u32;
        let (result, events) = capture_events(|| {
            launch_with(
                dir,
                version,
                Uuid::new_v4(),
                |_| Ok(false),
                |spawned, _| {
                    assert_eq!(spawned, package.as_path());
                    // 真实 CreateProcess 只需只读打开映像；只读共享不得阻止自身启动，
                    // 同时仍禁止在启动前替换或删除已校验文件。
                    assert!(File::open(spawned).is_ok(), "安装器启动必须能读取安装包");
                    assert!(
                        OpenOptions::new().write(true).open(spawned).is_err(),
                        "启动前不得替换已验证安装包"
                    );
                    Ok(7)
                },
                |_| {
                    waits += 1;
                    holding.borrow_mut().take();
                },
            )
        });
        assert_eq!(result, Ok(7));
        assert_eq!(waits, 1);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_wait")
                && event.contains("stage=verify_installer")
                && event.contains("attempt=1")),
            "必须记录校验阶段的共享冲突等待：{events:?}"
        );
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_recovered")
                && event.contains("stage=verify_installer")),
            "必须记录重新校验恢复：{events:?}"
        );
        assert!(dir.join(ATTEMPT).is_file());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn shared_package_blocks_launch_after_bounded_waits_without_spawning() -> Result<(), String> {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let package = package(dir, version);
        let holding = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&package)
            .map_err(io_error)?;
        let mut waits = 0_u32;
        let (result, events) = capture_events(|| {
            launch_with(
                dir,
                version,
                Uuid::new_v4(),
                |_| Ok(false),
                |_, _| panic!("安装包被占用时不得启动安装器"),
                |_| waits += 1,
            )
        });
        drop(holding);
        assert!(result.unwrap_err().contains("无法安全打开更新缓存"));
        assert_eq!(waits, RETRY_ATTEMPTS - 1);
        assert!(!dir.join(ATTEMPT).exists());
        assert!(package.is_file(), "占用失败不得删除已验证安装包");
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_exhausted")
                && event.contains("stage=verify_installer")),
            "必须记录校验等待超时：{events:?}"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn spawn_retries_short_sharing_conflict_but_not_permanent_failure() {
        let package = Path::new("installer.exe");
        let args = ["/JchUpdate", "/JchUpdateDiagnostic=test"];
        let mut attempts = 0_u32;
        let mut sleeps = 0_u32;
        let mut busy = |_: &Path, _: [&str; 2]| -> io::Result<u32> {
            attempts += 1;
            if attempts <= 2 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(77)
            }
        };
        let (result, events) = capture_events(|| {
            spawn_with_retries(package, args, &mut busy, |_| sleeps += 1)
        });
        assert_eq!(result.map_err(|error| error.raw_os_error()), Ok(77));
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, 2);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_wait")
                && event.contains("stage=spawn_installer")
                && event.contains("attempt=1")
                && event.contains("error_code=32")),
            "必须记录启动共享冲突与尝试次数：{events:?}"
        );
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_recovered")
                && event.contains("stage=spawn_installer")
                && event.contains("attempts=3")),
            "必须记录恢复：{events:?}"
        );

        let mut attempts = 0_u32;
        let mut sleeps = 0_u32;
        let mut denied = |_: &Path, _: [&str; 2]| -> io::Result<u32> {
            attempts += 1;
            Err(io::Error::from_raw_os_error(5))
        };
        let (result, events) = capture_events(|| {
            spawn_with_retries(package, args, &mut denied, |_| sleeps += 1)
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(attempts, 1, "非共享冲突不得重试");
        assert_eq!(sleeps, 0);
        assert!(
            !events.iter().any(|event| event.contains("update_installer_retry")),
            "永久失败不得伪装成重试：{events:?}"
        );

        let mut attempts = 0_u32;
        let mut sleeps = 0_u32;
        let mut occupied = |_: &Path, _: [&str; 2]| -> io::Result<u32> {
            attempts += 1;
            Err(io::Error::from_raw_os_error(32))
        };
        let (result, events) = capture_events(|| {
            spawn_with_retries(package, args, &mut occupied, |_| sleeps += 1)
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        assert_eq!(attempts, RETRY_ATTEMPTS);
        assert_eq!(sleeps, RETRY_ATTEMPTS - 1);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_retry_exhausted")
                && event.contains("stage=spawn_installer")),
            "必须记录等待耗尽：{events:?}"
        );
    }

    #[test]
    fn confirm_waits_for_visible_wizard_of_installer_pid() {
        let mut polls = 0_u32;
        let visible = |pid: u32| -> io::Result<bool> {
            assert_eq!(pid, 42);
            polls += 1;
            Ok(polls >= 3)
        };
        let alive = |pid: u32| -> io::Result<bool> {
            assert_eq!(pid, 42);
            Ok(true)
        };
        let mut sleeps = 0_u32;
        let (seen, events) = capture_events(|| confirm(42, visible, alive, |_| sleeps += 1));
        assert!(seen);
        assert_eq!(polls, 3);
        assert_eq!(sleeps, 2);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_wizard_visible")
                && event.contains("launcher_pid=42")
                && event.contains("attempts=3")),
            "必须记录向导确认结果：{events:?}"
        );
    }

    #[test]
    fn confirm_treats_early_exit_as_unconfirmed_and_stops_waiting() {
        let mut checks = 0_u32;
        let visible = |_pid: u32| -> io::Result<bool> { Ok(false) };
        let alive = |_pid: u32| -> io::Result<bool> {
            checks += 1;
            Ok(checks < 2)
        };
        let mut sleeps = 0_u32;
        let (seen, events) = capture_events(|| confirm(7, visible, alive, |_| sleeps += 1));
        assert!(!seen);
        assert_eq!(checks, 2, "提前退出后不得继续等待");
        assert_eq!(sleeps, 1);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_exited_before_wizard")
                && event.contains("launcher_pid=7")
                && event.contains("disposition=retain_install_entry")),
            "必须记录提前退出并保留安装入口：{events:?}"
        );
    }

    #[test]
    fn confirm_times_out_without_visible_wizard_and_keeps_entry() {
        let mut polls = 0_u32;
        let visible = |_pid: u32| -> io::Result<bool> {
            polls += 1;
            Ok(false)
        };
        let alive = |_pid: u32| -> io::Result<bool> { Ok(true) };
        let mut sleeps = 0_u32;
        let (seen, events) = capture_events(|| confirm(9, visible, alive, |_| sleeps += 1));
        assert!(!seen);
        assert_eq!(polls, WIZARD_ATTEMPTS);
        assert_eq!(sleeps, WIZARD_ATTEMPTS - 1);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_wizard_unconfirmed")
                && event.contains("reason=timeout")
                && event.contains("disposition=retain_install_entry")),
            "必须记录超时未确认并保留安装入口：{events:?}"
        );
    }

    #[test]
    fn confirm_survives_window_probe_error_until_window_appears() {
        let mut polls = 0_u32;
        let visible = |_pid: u32| -> io::Result<bool> {
            polls += 1;
            if polls == 1 {
                Err(io::Error::other("窗口枚举失败"))
            } else {
                Ok(true)
            }
        };
        let alive = |_pid: u32| -> io::Result<bool> { Ok(true) };
        let (seen, events) = capture_events(|| confirm(11, visible, alive, |_| {}));
        assert!(seen);
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_window_probe_failed")
                && event.contains("stage=visible_window")
                && event.contains("launcher_pid=11")),
            "必须记录探测失败并继续等待：{events:?}"
        );
    }

    #[test]
    fn installation_requires_a_visible_wizard_and_releases_the_cache_before_waiting() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let path = package(dir, version);
        for visible in [false, true] {
            let mut probes = 0;
            let mut first_alive_probe = true;
            let mut waits = Vec::new();
            let (result, events) = capture_events(|| {
                launch_and_confirm(
                    dir,
                    version,
                    |_| Ok(false),
                    |installer, args| {
                        assert_eq!(installer, path);
                        assert_eq!(args[0], "/JchUpdate");
                        Ok(42)
                    },
                    |pid| {
                        assert_eq!(pid, 42);
                        assert!(lock(dir).unwrap().is_some());
                        probes += 1;
                        Ok(probes > 1 && visible)
                    },
                    |_| {
                        if std::mem::take(&mut first_alive_probe) {
                            Err(io::Error::from_raw_os_error(5))
                        } else {
                            Ok(false)
                        }
                    },
                    |delay| waits.push(delay),
                )
            });
            assert_eq!(waits, [WIZARD_INTERVAL]);
            assert_eq!(result.is_ok(), visible);
            if !visible {
                assert!(result.unwrap_err().contains("重新点击安装"));
            }
            assert!(events.iter().any(|event| event.contains("stage=process_alive")));
            assert!(path.is_file());
        }
        Ok(())
    }

    #[test]
    fn unsupported_spawn_keeps_verified_package_and_reports_launch_not_cache_failure() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        package(dir, version);
        let error = launch_and_confirm(
            dir,
            version,
            |_| Ok(false),
            |_, _| Err(io::Error::from_raw_os_error(50)),
            |_| panic!("未启动不能确认窗口"),
            |_| panic!("未启动不能查询进程"),
            |_| panic!("不支持的操作不能自动重试"),
        ).unwrap_err();
        assert!(error.contains("os error 50"), "{error}");
        assert!(!error.contains("更新缓存"), "{error}");
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        Ok(())
    }

    #[test]
    fn installation_does_not_poll_for_a_wizard_after_spawn_failure() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        package(dir, version);
        let error = launch_and_confirm(
            dir,
            version,
            |_| Ok(false),
            |_, _| Err(io::Error::other("拒绝启动")),
            |_| panic!("未启动不能确认窗口"),
            |_| panic!("未启动不能查询进程"),
            |_| panic!("永久错误不等待"),
        ).unwrap_err();
        assert!(error.contains("拒绝启动"));
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        Ok(())
    }

    #[test]
    fn oversized_receipt_is_not_archived_as_a_completed_install() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        package(dir, version);
        let id = Uuid::new_v4();
        launch(dir, version, id, |_| Ok(false), |_, _| Ok(42))?;
        let receipt = dir.join(format!("installer-{}.result", id.simple()));
        let data = format!("completed{}", " ".repeat(64));
        fs::write(&receipt, &data).map_err(io_error)?;
        assert!(!settle(dir, |_| Ok(false)));
        assert_eq!(fs::read_to_string(receipt).map_err(io_error)?, data);
        assert!(!dir.join(format!("installer-{}.outcome", id.simple())).exists());
        assert_eq!(observe(dir)?.installable.as_deref(), Some(version));
        Ok(())
    }

    #[test]
    fn failed_spawn_clears_tracking_and_allows_immediate_retry() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        let package = package(dir, version);
        let first = Uuid::new_v4();
        let failed = launch_with(
            dir,
            version,
            first,
            |_| Ok(false),
            |_, _| Err(io::Error::other("启动被系统阻止")),
            |_| {},
        );
        assert!(failed.is_err());
        assert!(!dir.join(ATTEMPT).exists());
        assert!(package.is_file());
        assert_eq!(shared_status(dir), Status::Idle);

        let second = Uuid::new_v4();
        let mut spawned = None;
        launch_with(
            dir,
            version,
            second,
            |_| Ok(false),
            |spawned_package, _| {
                spawned = Some(spawned_package.to_owned());
                Ok(9)
            },
            |_| {},
        )?;
        assert_eq!(spawned.as_deref(), Some(package.as_path()));
        let attempt = read_attempt(dir).ok_or("缺少启动尝试记录")?;
        assert_eq!(attempt.id, second);
        assert_eq!(shared_status(dir), Status::Installing);
        Ok(())
    }
}
