//! One installation attempt owns the launch gate and, before installer acceptance, any recovery.
use super::{coordinator, key_at, user_session_key, wide, ControlEndpoint, ExitGuard, PROCESS_SYSTEM};
use crate::app_identity::{BACKGROUND_EXE, DESKTOP_EXE};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::{ffi::OsStringExt, fs::MetadataExt, io::{AsRawHandle, OwnedHandle}};
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_sys::Win32::{Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT}, Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT, System::Threading::WaitForSingleObject};

mod install;

const INTENT: &str = "intent.json";
const PLAN: &str = "stopped-host.json";
const ACCEPTED: &str = "accepted";
const RECOVER: &str = "recover";
const TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_FOREGROUND: &str = "install-foreground.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RecoveryModule { ScheduledTasks, CodeAgent, Clipboard }

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RecoveryPlan {
    pub resident: bool,
    pub autostart: bool,
    pub modules: Vec<RecoveryModule>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ForegroundClose {
    installer: u32,
    started: u64,
}

#[derive(Debug, Deserialize, Serialize)]
struct Intent {
    id: String,
    target: Option<String>,
    owner: u32,
    session: String,
    root: PathBuf,
    running: PathBuf,
    installer: Option<PathBuf>,
    accepts_background: bool,
}

trait MaintenanceSystem {
    type Process;
    type Gate;

    fn pid(&self) -> u32;
    fn session(&self) -> Result<&str, String>;
    fn directory(&self) -> Result<PathBuf, String>;
    fn registered_directory(&self) -> Result<Option<PathBuf>, String>;
    fn gate(&self, root: &Path, retain: bool) -> Result<Self::Gate, String>;
    fn exiting(&self) -> Result<bool, String>;
    fn open(&self, pid: u32) -> Result<Option<Self::Process>, String>;
    fn process_session(&self, process: &Self::Process) -> Result<String, String>;
    fn image(&self, process: &Self::Process) -> Result<PathBuf, String>;
    fn parent(&self, pid: u32) -> Result<u32, String>;
    fn descends(&self, pid: u32, ancestor: u32) -> Result<bool, String>;
    fn exited(&self, process: &Self::Process, timeout: Duration) -> Result<bool, String>;
    fn terminate(&self, pid: u32, original: &Self::Process) -> Result<(), String>;
    fn processes(&self, visit: impl FnMut(u32, &std::ffi::OsStr) -> Result<(), String>) -> Result<(), String>;
    fn registered_install_root(&self) -> Result<Option<PathBuf>, String>;
    fn birth(&self, process: &Self::Process) -> Result<u64, String>;
    fn cli_image(&self) -> Result<PathBuf, String>;
    fn now(&self) -> std::time::Instant;
    fn wait(&self, duration: Duration);
    fn idle_windows(
        &self, directory: &Path, active: impl Fn() -> Result<(), String>,
        stop: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String>;
    fn close_foreground(&self, running: &Path, pid: u32, original: &Self::Process,
        deadline: std::time::Instant, active: &impl Fn() -> Result<(), String>) -> Result<(), String>;
    fn stop_host(&self, running: &Path, pid: u32, request: &str) -> Result<(), String>;
    fn stop_modules(
        &self, gate: Self::Gate, snapshot: impl FnOnce() -> Result<(), String>,
        engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<Self::Gate, String>;
}

struct Windows;

impl MaintenanceSystem for Windows {
    type Process = OwnedHandle;
    type Gate = ExitGuard;

    fn pid(&self) -> u32 { std::process::id() }
    fn session(&self) -> Result<&str, String> { user_session_key() }
    fn directory(&self) -> Result<PathBuf, String> { crate::app_paths::application_directory() }
    fn registered_directory(&self) -> Result<Option<PathBuf>, String> { crate::app_paths::installed_directory() }
    fn gate(&self, root: &Path, retain: bool) -> Result<Self::Gate, String> {
        let name = name(root)?;
        if retain { ExitGuard::retain_named(&name) } else { ExitGuard::acquire_named(&name) }
    }
    fn exiting(&self) -> Result<bool, String> { super::exiting() }
    fn open(&self, pid: u32) -> Result<Option<Self::Process>, String> { open_process(pid) }
    fn process_session(&self, process: &Self::Process) -> Result<String, String> { (PROCESS_SYSTEM.peer_session)(process) }
    fn image(&self, process: &Self::Process) -> Result<PathBuf, String> { process_image(process) }
    fn parent(&self, pid: u32) -> Result<u32, String> { coordinator::parent_process(pid) }
    fn descends(&self, pid: u32, ancestor: u32) -> Result<bool, String> { coordinator::descends_from(pid, ancestor) }
    fn exited(&self, process: &Self::Process, timeout: Duration) -> Result<bool, String> { exited(process, timeout) }
    fn terminate(&self, pid: u32, original: &OwnedHandle) -> Result<(), String> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        // SAFETY: 原进程句柄持续持有；取得终止权后再确认原进程仍在，排除 PID 复用。
        let raw = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if raw.is_null() { return Err(error(io::Error::last_os_error())); }
        // SAFETY: 成功打开的句柄只交给一个所有者。
        let target = unsafe { OwnedHandle::from_raw_handle(raw) };
        if exited(original, Duration::ZERO)? { return Ok(()); }
        // SAFETY: 仅对安装已核实归属的前台、后台或引擎使用此句柄。
        if unsafe { TerminateProcess(target.as_raw_handle(), 1) } == 0 {
            return Err(error(io::Error::last_os_error()));
        }
        Ok(())
    }
    fn registered_install_root(&self) -> Result<Option<PathBuf>, String> {
        install::registered_install_root()
    }
    fn birth(&self, process: &OwnedHandle) -> Result<u64, String> {
        install::birth(process)
    }
    fn processes(&self, mut visit: impl FnMut(u32, &std::ffi::OsStr) -> Result<(), String>) -> Result<(), String> {
        coordinator::process_entries(|entry, name| visit(entry.th32ProcessID, name))
    }
    fn cli_image(&self) -> Result<PathBuf, String> {
        Ok(directories_next::BaseDirs::new().ok_or("无法确认当前用户的 WindowsApps")?
            .data_local_dir().join("Microsoft/WindowsApps").join("jchocr.exe"))
    }
    fn now(&self) -> std::time::Instant { std::time::Instant::now() }
    fn wait(&self, duration: Duration) { std::thread::sleep(duration); }
    fn idle_windows(
        &self, directory: &Path, active: impl Fn() -> Result<(), String>,
        stop: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        coordinator::idle_windows(directory, active, stop)
    }
    fn close_foreground(&self, running: &Path, pid: u32, original: &OwnedHandle,
        deadline: std::time::Instant, active: &impl Fn() -> Result<(), String>) -> Result<(), String> {
        coordinator::request_install_close(running, pid, original, deadline, active)
    }
    fn stop_host(&self, running: &Path, pid: u32, request: &str) -> Result<(), String> {
        ControlEndpoint::Background.maintenance_at(running, pid, request, TIMEOUT).map(drop)
    }
    fn stop_modules(
        &self, gate: Self::Gate, snapshot: impl FnOnce() -> Result<(), String>,
        engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<Self::Gate, String> {
        coordinator::settle_idle_modules(gate, snapshot, engine)
    }
}

struct Attempt<G> {
    path: PathBuf,
    intent: Intent,
    _gate: G,
}

impl<G> Attempt<G> {
    fn begin(system: &impl MaintenanceSystem<Gate = G>, path: PathBuf, intent: Intent) -> Result<Self, String> {
        let gate = system.gate(&intent.root, false)?;
        Self::with_gate(path, intent, gate)
    }

    fn with_gate(path: PathBuf, intent: Intent, gate: G) -> Result<Self, String> {
        save(&path, INTENT, &intent)?;
        tracing::info!(event = "maintenance_gate_acquired", operation_id = %intent.id, target = ?intent.target,
            installation = %intent.root.display(), program_directory = %intent.running.display());
        Ok(Self { path, intent, _gate: gate })
    }

    fn stop_idle_with(
        &self, system: &impl MaintenanceSystem<Gate = G>, inspect_engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let _entered = crate::logging::operation_span_with_id("app_update", "maintenance_preflight", &self.intent.id).entered();
        let started = std::time::Instant::now();
        tracing::info!(event = "maintenance_preflight_requested", installation = %self.intent.root.display(),
            program_directory = %self.intent.running.display(), target = ?self.intent.target);
        let result = system.idle_windows(
            &self.intent.running, || verify_active(&self.path), || self.stop_host(system, inspect_engine),
        );
        match &result {
            Ok(()) => tracing::info!(event = "maintenance_preflight_idle", elapsed_ms = crate::logging::elapsed_ms(started)),
            Err(reason) => tracing::warn!(event = "maintenance_preflight_refused",
                elapsed_ms = crate::logging::elapsed_ms(started), reason = %crate::logging::safe_error(reason)),
        }
        result
    }

    fn stop_host(&self, system: &impl MaintenanceSystem<Gate = G>, inspect_engine: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let running = &self.intent.running;
        let hosts = relevant_processes(system, running, &[BACKGROUND_EXE, "snap-ocr-worker.exe"])?;
        tracing::info!(event = "maintenance_background_observed", processes = hosts.len());
        match hosts.as_slice() {
            [] => inspect_engine(),
            [(pid, image, handle)] if image.file_name().is_some_and(|file| file.eq_ignore_ascii_case(std::ffi::OsStr::new(BACKGROUND_EXE))) => {
                let attempt = self.path.to_str().ok_or("维护目录不能以 UTF-8 表示")?;
                tracing::info!(event = "maintenance_host_stop_requested", peer_pid = *pid, program = %image.display(), timeout_ms = 30_000);
                let result = system.stop_host(running, *pid, &format!("maintenance-stop:{attempt}"));
                // The reply is only receipt of the request; the original handle confirms termination.
                if let Err(reason) = result {
                    if optional_file(&self.path, "host-committed")?.as_deref() != Some(self.intent.id.as_bytes()) {
                        return Err(reason);
                    }
                    tracing::warn!(event = "maintenance_host_reply_lost", peer_pid = *pid, "使用已记录的提交回执等待原后台终态");
                }
                tracing::info!(event = "maintenance_host_exit_waiting", peer_pid = *pid, timeout_ms = 5_000);
                if !system.exited(handle, Duration::from_secs(5))? {
                    tracing::warn!(event = "maintenance_host_exit_timeout", peer_pid = *pid, timeout_ms = 5_000);
                    return Err("统一后台尚未确认退出；未启动安装器".into());
                }
                mark(&self.path, "host-exited", self.intent.id.as_bytes())?;
                tracing::info!(event = "maintenance_host_exited", operation_id = %self.intent.id, peer_pid = *pid);
                Ok(())
            }
            _ => Err("无法确认原版后台已安全停止；请从原版托盘退出后重试".into()),
        }
    }
}

fn recovery_candidate(path: &Path, intent: &Intent) -> Result<Option<bool>, String> {
    if !intent.accepts_background || optional_file(path, ACCEPTED)?.is_some() {
        return Ok(None);
    }
    // `host-exited` is written only after observing the original process handle signal.
    // Never open the old PID again: it might already belong to a different process.
    let Some(receipt) = optional_file(path, "host-exited")? else { return Ok(None) };
    if receipt != intent.id.as_bytes() { return Err("后台退出回执与本次尝试不匹配".into()); }
    let stopped: StoppedHost = read(path, PLAN)?;
    if stopped.pid == 0 { return Err("原后台代次无法核实".into()); }
    Ok(stopped.recovery.resident.then_some(stopped.recovery.autostart))
}

pub fn take_recovery(path: &Path) -> Result<RecoveryPlan, String> {
    take_recovery_with(&Windows, path)
}

fn take_recovery_with(system: &impl MaintenanceSystem, path: &Path) -> Result<RecoveryPlan, String> {
    if system.exiting()? { return Err("存在更新或退出决定，未恢复旧后台".into()); }
    let intent = current_intent(system, path)?;
    let owner = system.open(intent.owner)?.ok_or("发起本次恢复的前台已退出")?;
    if same_session_image(system, &owner)? != intent.running.join(DESKTOP_EXE) {
        return Err("发起恢复的前台已经变更".into());
    }
    consume_recovery(path, &intent)
}

fn consume_recovery(path: &Path, intent: &Intent) -> Result<RecoveryPlan, String> {
    if intent.target.is_none() || recovery_candidate(path, intent)?.is_none() {
        return Err("不存在允许恢复的后台".into());
    }
    let authorization = optional_file(path, RECOVER)?.ok_or("恢复凭据不可用或已使用")?;
    if authorization != intent.id.as_bytes() { return Err("恢复凭据不匹配".into()); }
    // Remove the authorization before starting any module. A failed module never replays the others.
    fs::remove_file(path.join(RECOVER)).map_err(error)?;
    tracing::info!(event = "maintenance_recovery_consumed", operation_id = %intent.id);
    read::<StoppedHost>(path, PLAN).map(|stopped| stopped.recovery)
}

#[derive(Deserialize, Serialize)]
struct StoppedHost { pid: u32, recovery: RecoveryPlan }

pub fn verify_stop(path: &Path) -> Result<(), String> {
    current_intent(&Windows, path).and_then(|intent| verify_owner(&Windows, path, &intent))
}

pub struct HostStop<'a, G = ExitGuard> { path: &'a Path, intent: Intent, _gate: G }

impl<'a> HostStop<'a> {
    pub fn verify(path: &'a Path) -> Result<Self, String> {
        Self::verify_with(&Windows, path)
    }

    pub fn stop(self, plan: impl FnOnce() -> Result<RecoveryPlan, String>, engine: impl FnOnce() -> Result<(), String>) -> Result<ExitGuard, String> {
        self.stop_with(&Windows, plan, engine)
    }
}

impl<'a, G> HostStop<'a, G> {
    fn verify_with(system: &impl MaintenanceSystem<Gate = G>, path: &'a Path) -> Result<Self, String> {
        let intent = current_intent(system, path)?;
        let gate = system.gate(&intent.root, true)?;
        verify_owner(system, path, &intent)?;
        Ok(Self { path, intent, _gate: gate })
    }

    fn stop_with(
        self, system: &impl MaintenanceSystem<Gate = G>, plan: impl FnOnce() -> Result<RecoveryPlan, String>,
        engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<G, String> {
        let _entered = crate::logging::operation_span_with_id("app_update", "stop_host", &self.intent.id).entered();
        let result = system.stop_modules(self._gate, || {
            verify_owner(system, self.path, &self.intent)?;
            let recovery = plan()?;
            if self.intent.target.is_some() {
                save(self.path, PLAN, &StoppedHost { pid: system.pid(), recovery })?;
            }
            Ok(())
        }, engine);
        match &result {
            Ok(_) => {
                if let Err(reason) = mark(self.path, "host-committed", self.intent.id.as_bytes()) {
                    tracing::warn!(event = "maintenance_host_receipt_failed", reason = %crate::logging::safe_error(&reason));
                }
                tracing::info!(event = "maintenance_host_stop_committed");
            }
            Err(reason) => tracing::warn!(event = "maintenance_host_stop_refused", reason = %crate::logging::safe_error(reason)),
        }
        result
    }
}

fn verify_owner(system: &impl MaintenanceSystem, path: &Path, intent: &Intent) -> Result<(), String> {
    let owner = system.open(intent.owner)?.ok_or("维护发起进程已经退出")?;
    let image = same_session_image(system, &owner)?;
    let desktop = intent.running.join(DESKTOP_EXE).canonicalize().map_err(error)?;
    if image != desktop && !(intent.target.is_none() && helper_matches(&image, path, &desktop)?) {
        return Err("维护凭据不属于本安装的前台".into());
    }
    if optional_file(path, ACCEPTED)?.is_some() { return Err("安装器已经接管维护".into()); }
    verify_active(path)
}

fn verify_active(path: &Path) -> Result<(), String> {
    if optional_file(path, "release")?.is_some() { return Err("安装程序已经撤销维护".into()); }
    Ok(())
}

fn current_intent(system: &impl MaintenanceSystem, path: &Path) -> Result<Intent, String> {
    let intent: Intent = read(path, INTENT)?;
    check_identity(&intent, &system.directory()?, system.session()?)?;
    installation(system, &intent.root, &intent.running)?;
    Ok(intent)
}

fn check_identity(intent: &Intent, running: &Path, session: &str) -> Result<(), String> {
    if intent.running != running || intent.session != session {
        return Err("维护凭据不属于当前安装或会话".into());
    }
    Ok(())
}

pub fn require_install_ready() -> Result<(), String> {
    require_install_ready_with(&Windows)
}

fn require_install_ready_with(system: &impl MaintenanceSystem) -> Result<(), String> {
    let running = system.directory()?;
    let root = gate_root_with(&running, || system.registered_directory())?;
    require_ready_at(root, &running)?;
    install::require_previous_exited(system, &running)
}

fn require_ready_at(root: &Path, running: &Path) -> Result<(), String> {
    let incomplete = || "上次安装尚未完成；请重新运行同一个安装包恢复后，再启动秒启工具箱".to_owned();
    // 只有完成整套切换的编号目录独立于根目录的旧回退记录；仍检查本次部署记录。
    if (root == running || crate::app_paths::install_root(running) == running)
        && optional_file(&root.join(".jchtools-install-rollback"), "unfinished")?.is_some()
    {
        return Err(incomplete());
    }
    let isolated = if root == running { None } else { optional_file(running, ".jchtools-deployment-isolated")? };
    for entry in fs::read_dir(root).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.strip_prefix("JchTools-deployment-")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        {
            continue;
        }
        let journal = entry.path();
        let meta = fs::symlink_metadata(&journal).map_err(error)?;
        if !meta.is_dir() || reparse(&meta) { return Err(incomplete()); }
        let Some(pending) = optional_file(&journal, "unfinished")? else { continue };
        if pending.is_empty() {
            if !isolated.as_ref().is_some_and(|list| list.split(|&byte| byte == b'\n').any(|line| line == name.as_bytes())) {
                return Err(incomplete());
            }
        } else if (pending == b"." && running == root)
            || running.file_name().and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.as_bytes().eq_ignore_ascii_case(&pending))
        {
            return Err(incomplete());
        }
    }
    Ok(())
}

pub(super) fn gate_root(running: &Path) -> Result<&Path, String> {
    gate_root_with(running, crate::app_paths::installed_directory)
}

fn gate_root_with(
    running: &Path, registered: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<&Path, String> {
    let marked = crate::app_paths::install_root(running);
    if marked != running || !numbered_directory(running) { return Ok(marked); }
    if let Some(registered) = registered()? {
        if registered.canonicalize().map_err(error)? == running {
            return running.parent().ok_or_else(|| "无法确认已登记编号目录的安装根".into());
        }
    }
    Ok(running)
}

fn numbered_directory(running: &Path) -> bool {
    running.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
        name.strip_prefix("秒启工具箱-update-").or_else(|| name.strip_prefix("JchTools-update-"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn installation(system: &impl MaintenanceSystem, root: &Path, running: &Path) -> Result<(PathBuf, PathBuf), String> {
    let root = canonical_dir(root)?;
    let running = canonical_dir(running)?;
    if gate_root_with(&running, || system.registered_directory())? != root {
        return Err("实际程序目录与维护安装根不匹配".into());
    }
    Ok((root, running))
}

fn owned_cli(system: &impl MaintenanceSystem, path: &Path) -> Result<PathBuf, String> {
    let expected = system.cli_image()?;
    let path = path.canonicalize().map_err(error)?;
    if path != expected.canonicalize().map_err(error)? { return Err("命令入口不属于当前用户".into()); }
    Ok(path)
}

/// Entry from Inno. The guard remains open until the verified installer exits or releases it.
pub fn run_installer_helper(
    args: impl Iterator<Item = OsString>,
    inspect_engine: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    run_installer_helper_with(&Windows, args, inspect_engine)
}

fn run_installer_helper_with(
    system: &impl MaintenanceSystem, mut args: impl Iterator<Item = OsString>,
    inspect_engine: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let [Some(root), Some(running), Some(cli), Some(pid), Some(path)] = std::array::from_fn(|_| args.next()) else {
        return Err("安装器维护参数不完整".into());
    };
    let first = args.next();
    let (parent, install) = if first.as_deref() == Some(std::ffi::OsStr::new("install")) {
        (None, true)
    } else {
        let parent = first.as_ref().map(parse_pid).transpose()?;
        let mode = args.next();
        if mode.as_deref().is_some_and(|arg| arg != "install") {
            return Err("安装器维护参数无效".into());
        }
        (parent, mode.is_some())
    };
    if args.next().is_some() { return Err("安装器维护参数无效".into()); }
    let pid = parse_pid(&pid)?;
    let path = canonical_dir(Path::new(&path))?;
    let operation_id = path.file_name().and_then(|part| part.to_str())
        .and_then(|name| name.strip_prefix("handoff-").or_else(|| name.strip_prefix("maintenance-")))
        .unwrap_or("unverified");
    let _entered = crate::logging::operation_span_with_id("installer", "maintenance", operation_id).entered();
    tracing::info!(event = "maintenance_helper_received", installer_pid = pid, parent_pid = ?parent, install,
        install_root = %Path::new(&root).display(), program_directory = %Path::new(&running).display());
    let result = installer_helper(system, Path::new(&root), Path::new(&running), &cli, pid, &path, parent, install, inspect_engine);
    if let Err(reason) = &result {
        let _ = mark(&path, "rejected", reason.as_bytes());
        tracing::warn!(event = "maintenance_helper_rejected", installer_pid = pid, reason = %crate::logging::safe_error(reason));
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn installer_helper(
    system: &impl MaintenanceSystem, root: &Path, running: &Path, cli: &OsString, pid: u32, path: &Path, parent: Option<u32>,
    install: bool, inspect_engine: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let (root, running) = installation(system, root, running)?;
    if install {
        install::verify_registration(system, &root, &running)?;
    }
    let process = system.open(pid)?.ok_or("安装程序已经退出")?;
    let _ = same_session_image(system, &process)?;
    if system.parent(system.pid())? != pid { return Err("维护工具不是本次安装器的子进程".into()); }
    if install {
        let controller = system.open(system.pid())?.ok_or("无法核实安装维护工具")?;
        let image = same_session_image(system, &controller)?;
        let expected = std::ffi::OsStr::new("JchTools-maintenance.exe");
        if system.birth(&process)? > system.birth(&controller)?
            || image.file_name() != Some(expected) || (parent.is_none() && image.parent() != Some(path)) {
            return Err("无法核实安装进程与维护工具的归属".into());
        }
    }
    let cli = (!install && cli != "-" && !cli.is_empty()).then(|| owned_cli(system, Path::new(cli))).transpose()?;
    let verify_cli_idle = || -> Result<(), String> {
        if let Some(path) = cli.as_deref() {
            let parent = path.parent().ok_or("无法确认命令目录")?;
            if !relevant_processes(system, parent, &["jchocr.exe"])?.is_empty() {
                return Err("jchocr 尚未退出；请结束命令后重试".into());
            }
        }
        Ok(())
    };
    let (operation_id, guard) = if let Some(parent) = parent {
        let intent: Intent = read(path, INTENT)?;
        check_identity(&intent, &running, system.session()?)?;
        if intent.owner != parent || intent.root != root || intent.target.is_none() {
            return Err("安装程序与已验证的更新交接不匹配".into());
        }
        verify_owner(system, path, &intent)?;
        if path.file_name().is_none_or(|name| name != std::ffi::OsStr::new(&format!("handoff-{}", intent.id))) {
            return Err("维护尝试目录与更新凭据不匹配".into());
        }
        // The installer can launch this controller before its spawning thread has recorded the PID.
        let mut launcher_data = optional_file(path, "launcher.json")?;
        if launcher_data.is_none() {
            tracing::info!(event = "maintenance_launcher_receipt_waiting", installer_pid = pid, timeout_ms = 2_000);
            let deadline = system.now() + Duration::from_secs(2);
            while launcher_data.is_none() && system.now() < deadline {
                system.wait(Duration::from_millis(15));
                launcher_data = optional_file(path, "launcher.json")?;
            }
        }
        let launcher: u32 = serde_json::from_slice(
            &launcher_data.ok_or("尚未确认被验证安装包的进程")?,
        ).map_err(error)?;
        let launcher_process = system.open(launcher)?.ok_or("无法确认已验证更新包的启动进程")?;
        if Some(same_session_image(system, &launcher_process)?) != intent.installer ||
            !system.descends(pid, launcher)? {
            return Err("安装器工作进程不属于已验证的更新包".into());
        }
        let guard = system.gate(&root, true)?;
        if !install { verify_cli_idle()?; }
        (intent.id, guard)
    } else {
        let id = installer_attempt_id(path, pid)?;
        let intent = Intent {
            id: id.to_owned(), target: None, owner: system.pid(),
            session: system.session()?.to_owned(), root: root.clone(), running: running.clone(),
            installer: None, accepts_background: false,
        };
        let attempt = if install {
            // 安装已获确认。保留当前门的另一个句柄，托盘取消时也不会放行。
            // 若原持有者恰好释放，重新创建门。
            let guard = system.gate(&root, false)
                .or_else(|_| system.gate(&root, true))
                .or_else(|_| system.gate(&root, false))?;
            Attempt::with_gate(path.to_owned(), intent, guard)?
        } else {
            let attempt = Attempt::begin(system, path.to_owned(), intent)?;
            // 卸载与正常启动共用事务边界，不能因根目录保留旧材料就拒绝已切换的整套新版。
            require_ready_at(&root, &running)?;
            verify_cli_idle()?;
            attempt.stop_idle_with(system, inspect_engine)?;
            attempt
        };
        (attempt.intent.id, attempt._gate)
    };
    let active = || {
        if system.exited(&process, Duration::ZERO)? || optional_file(path, "release")?.is_some() {
            return Err("交接前安装进程已经退出或撤销维护".into());
        }
        Ok(())
    };
    active()?;
    if install {
        let authorize_foreground = || {
            // 新旧版本的控制器字节不同；在现有租约内另行授权前台退出通道，不授权其他 IPC。
            if parent.is_none() {
                save(path, INSTALL_FOREGROUND, &ForegroundClose { installer: pid, started: system.birth(&process)? })?;
            }
            Ok(())
        };
        if let Err(reason) = install::stop(system, &root, &running, &active, authorize_foreground) {
            active()?;
            tracing::warn!(event = "maintenance_install_switch_required", reason = %crate::logging::safe_error(&reason));
            mark(path, "isolated", reason.as_bytes())?;
        }
        active()?;
    }
    acknowledge_installer(path, &operation_id, pid, system.pid())?;
    while !system.exited(&process, Duration::from_millis(100))? {
        if optional_file(path, "release")?.is_some_and(|bytes| receipt_pid(&bytes) == Some(pid)) { break; }
    }
    drop(guard);
    release_installer(path, &operation_id, pid)
}

fn installer_attempt_id(path: &Path, pid: u32) -> Result<&str, String> {
    path.file_name().and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("maintenance-"))
        .filter(|id| id.starts_with(&format!("{pid}-")) && id.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
        .ok_or_else(|| "安装器维护尝试标识无效".into())
}

fn acknowledge_installer(path: &Path, operation_id: &str, pid: u32, keeper: u32) -> Result<(), String> {
    mark(path, "keeper", keeper.to_string().as_bytes())?;
    mark(path, ACCEPTED, pid.to_string().as_bytes())?;
    tracing::info!(event = "maintenance_installer_accepted", %operation_id, installer_pid = pid, keeper_pid = keeper);
    Ok(())
}

fn release_installer(path: &Path, operation_id: &str, pid: u32) -> Result<(), String> {
    mark(path, "released", pid.to_string().as_bytes())?;
    tracing::info!(event = "maintenance_installer_released", %operation_id, installer_pid = pid);
    Ok(())
}

#[cfg(test)]
fn accepted(path: &Path) -> Result<Option<u32>, String> {
    optional_file(path, ACCEPTED)?.map(|bytes| receipt_pid(&bytes).ok_or_else(|| "安装器交接回执无效".into())).transpose()
}

fn receipt_pid(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes).ok()?.trim_end_matches(['\r', '\n']).parse().ok().filter(|pid| *pid != 0)
}

fn parse_pid(arg: &OsString) -> Result<u32, String> {
    arg.to_str().and_then(|s| receipt_pid(s.as_bytes())).ok_or_else(|| "维护进程号无效".into())
}

fn name(dir: &Path) -> Result<Vec<u16>, String> { Ok(wide(&format!(r"Local\{}", key_at(dir)?))) }

fn canonical_dir(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() { return Err("维护路径必须是绝对目录".into()); }
    let data = fs::symlink_metadata(path).map_err(error)?;
    if !data.is_dir() || reparse(&data) { return Err("维护目录不是普通目录".into()); }
    path.canonicalize().map_err(error)
}

fn reparse(data: &fs::Metadata) -> bool { data.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 }

fn optional_file(dir: &Path, filename: &str) -> Result<Option<Vec<u8>>, String> {
    let location = dir.join(filename);
    match fs::symlink_metadata(&location) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(error(e)),
        Ok(meta) if !meta.is_file() || reparse(&meta) || meta.len() > 32_768 => Err("维护凭据文件不安全".into()),
        Ok(_) => {
            let mut bytes = Vec::new();
            File::open(location).map_err(error)?.take(32_769).read_to_end(&mut bytes).map_err(error)?;
            if bytes.len() > 32_768 { return Err("维护凭据超长".into()); }
            Ok(Some(bytes))
        }
    }
}

fn mark(dir: &Path, filename: &str, bytes: &[u8]) -> Result<(), String> {
    let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(error)?;
    staged.write_all(bytes).map_err(error)?;
    staged.as_file().sync_all().map_err(error)?;
    staged.persist_noclobber(dir.join(filename)).map_err(error)?;
    Ok(())
}

fn read<T: serde::de::DeserializeOwned>(dir: &Path, filename: &str) -> Result<T, String> {
    let bytes = optional_file(dir, filename)?.ok_or("尚无维护凭据")?;
    serde_json::from_slice(&bytes).map_err(error)
}

fn save(dir: &Path, filename: &str, data: &impl Serialize) -> Result<(), String> {
    mark(dir, filename, &serde_json::to_vec(data).map_err(error)?)
}

fn error(error: impl std::fmt::Display) -> String { format!("维护交接失败：{error}") }

fn open_process(pid: u32) -> Result<Option<OwnedHandle>, String> {
    process_open_result((PROCESS_SYSTEM.open)(pid))
}

fn process_open_result<T>(result: io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(process) => Ok(Some(process)),
        Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER.cast_signed()) => Ok(None),
        Err(e) => Err(error(e)),
    }
}

fn same_session_image<S: MaintenanceSystem>(system: &S, process: &S::Process) -> Result<PathBuf, String> {
    if system.process_session(process)? != system.session()? { return Err("维护进程不属于当前用户会话".into()); }
    system.image(process)
}

fn process_image(process: &OwnedHandle) -> Result<PathBuf, String> {
    let mut path = vec![0; 32_768];
    let len = (PROCESS_SYSTEM.image)(process, &mut path).map_err(error)?;
    PathBuf::from(OsString::from_wide(&path[..len])).canonicalize().map_err(error)
}

pub(super) fn helper_process(pid: u32) -> Result<OwnedHandle, String> {
    helper_process_with(&Windows, pid)
}

fn helper_process_with<S: MaintenanceSystem>(system: &S, pid: u32) -> Result<S::Process, String> {
    let process = system.open(pid)?.ok_or("安装维护进程已退出")?;
    let image = same_session_image(system, &process)?;
    let Some(dir) = image.parent() else { return Err("无法确认维护程序目录".into()); };
    let intent = current_intent(system, dir)?;
    let desktop = intent.running.join(DESKTOP_EXE).canonicalize().map_err(error)?;
    if intent.owner == pid && intent.target.is_none() && helper_matches(&image, dir, &desktop)? {
        return Ok(process);
    }
    Err("进程不是本安装的维护工具".into())
}

/// 只用于前台退出监听；控制、卸载和后台仍沿用原有的维护工具校验。
pub(super) fn installer_foreground_helper(pid: u32) -> Result<OwnedHandle, String> {
    installer_foreground_helper_with(&Windows, pid)
}

fn installer_foreground_helper_with<S: MaintenanceSystem>(system: &S, pid: u32) -> Result<S::Process, String> {
    let unverified = || "无法核实已确认安装的前台关闭请求".to_owned();
    let process = system.open(pid)?.ok_or_else(unverified)?;
    let image = same_session_image(system, &process)?;
    let dir = image.parent().ok_or_else(unverified)?;
    if image.file_name() != Some(std::ffi::OsStr::new("JchTools-maintenance.exe")) || !system.exiting()? {
        return Err(unverified());
    }
    let intent = current_intent(system, dir)?;
    let authorization: ForegroundClose = read(dir, INSTALL_FOREGROUND)?;
    if intent.target.is_some()
        || intent.owner != pid
        || intent.id != installer_attempt_id(dir, authorization.installer)?
        || system.parent(pid)? != authorization.installer
    {
        return Err(unverified());
    }
    let installer = system.open(authorization.installer)?.ok_or_else(unverified)?;
    let _ = same_session_image(system, &installer)?;
    if system.birth(&installer)? != authorization.started
        || authorization.started >= system.birth(&process)?
        || system.exited(&installer, Duration::ZERO)?
    {
        return Err(unverified());
    }
    verify_active(dir)?;
    Ok(process)
}

fn helper_matches(image: &Path, path: &Path, desktop: &Path) -> Result<bool, String> {
    if !image.eq(path.join("JchTools-maintenance.exe").as_path()) { return Ok(false); }
    files_equal(File::open(image).map_err(error)?, File::open(desktop).map_err(error)?).map_err(error)
}

fn files_equal(mut a: impl Read, mut b: impl Read) -> io::Result<bool> {
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    loop {
        let count = a.read(&mut left)?;
        let mut received = 0;
        while received < count {
            let n = b.read(&mut right[received..count])?;
            if n == 0 { return Ok(false); }
            received += n;
        }
        if count == 0 { return Ok(b.read(&mut right[..1])? == 0); }
        if left[..count] != right[..count] { return Ok(false); }
    }
}

fn exited(process: &OwnedHandle, timeout: Duration) -> Result<bool, String> {
    // SAFETY: This process handle was opened with synchronization rights.
    let result = unsafe { WaitForSingleObject(process.as_raw_handle(), timeout.as_millis() as u32) };
    process_wait_result(result, io::Error::last_os_error)
}

fn process_wait_result(result: u32, last_error: impl FnOnce() -> io::Error) -> Result<bool, String> {
    match result {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(error(last_error())),
    }
}

pub(super) fn foreground_at(pid: u32, running: &Path) -> Result<Option<OwnedHandle>, String> {
    foreground_at_with(&Windows, pid, running)
}

fn foreground_at_with<S: MaintenanceSystem>(system: &S, pid: u32, running: &Path) -> Result<Option<S::Process>, String> {
    let Some(handle) = system.open(pid)? else { return Ok(None); };
    if system.process_session(&handle)? != system.session()? { return Ok(None); }
    if system.image(&handle)? == running.join(DESKTOP_EXE) { Ok(Some(handle)) } else { Ok(None) }
}

pub(super) fn background_at(pid: u32, running: &Path) -> Result<OwnedHandle, String> {
    background_at_with(&Windows, pid, running)
}

fn background_at_with<S: MaintenanceSystem>(system: &S, pid: u32, running: &Path) -> Result<S::Process, String> {
    let handle = system.open(pid)?.ok_or("后台已退出")?;
    if same_session_image(system, &handle)? == running.join(BACKGROUND_EXE) { Ok(handle) }
    else { Err("后台控制不属于目标安装".into()) }
}

fn relevant_processes<S: MaintenanceSystem>(
    system: &S, directory: &Path, names: &[&str],
) -> Result<Vec<(u32, PathBuf, S::Process)>, String> {
    let mut matches = Vec::new();
    system.processes(|pid, name| {
        if !names.iter().any(|candidate| name.eq_ignore_ascii_case(std::ffi::OsStr::new(candidate))) { return Ok(()); }
        let Some(handle) = system.open(pid)? else { return Ok(()); };
        if system.process_session(&handle)? != system.session()? { return Ok(()); }
        let path = system.image(&handle)?;
        if path.parent() == Some(directory) { matches.push((pid, path, handle)); }
        Ok(())
    })?;
    Ok(matches)
}

#[cfg(test)]
#[path = "maintenance/transactions.rs"]
mod transaction_tests;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn acceptance_only_accepts_one_nonzero_installer_pid() {
        assert_eq!(receipt_pid(b"123\r\n"), Some(123));
        for bad in [&b"0"[..], b"", b"123\n456", b"123 " , b"-1"] { assert_eq!(receipt_pid(bad), None); }
    }

    fn sample_intent(root: &Path) -> Intent {
        Intent {
            id: "first".into(), target: Some("1.2.3".into()), owner: 100,
            session: "session-a".into(), root: root.to_owned(), running: root.to_owned(),
            installer: None, accepts_background: true,
        }
    }

    #[test]
    fn a_failed_recovery_consumer_cannot_replay_another_modules_start() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let intent = sample_intent(root);
        let plan = RecoveryPlan { resident: true, autostart: false,
            modules: vec![RecoveryModule::ScheduledTasks, RecoveryModule::Clipboard] };
        save(root, PLAN, &StoppedHost { pid: 100, recovery: plan }).unwrap();
        mark(root, RECOVER, b"first").unwrap();
        assert!(check_identity(&intent, root, "session-b").is_err());
        assert!(check_identity(&intent, &root.join("other"), "session-a").is_err());
        mark(root, "host-exited", b"first").unwrap();
        let consumed = consume_recovery(root, &intent).unwrap();
        assert_eq!(consumed.modules, [RecoveryModule::ScheduledTasks, RecoveryModule::Clipboard]);
        assert!(consume_recovery(root, &intent).unwrap_err().contains("已使用"));
    }

    #[test]
    fn gate_handoff_is_continuous_until_the_keeper_releases() {
        let _serial = crate::test_support::env_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let gate = super::super::gate_name().unwrap();
        let initiating_process = ExitGuard::acquire_named(&gate).unwrap();
        let keeper = ExitGuard::retain_named(&gate).unwrap();
        drop(initiating_process);
        assert!(ExitGuard::acquire_named(&gate).is_err());
        drop(keeper);
        assert!(ExitGuard::retain_named(&gate).is_err());
        assert!(ExitGuard::acquire_named(&gate).is_ok());
    }

    #[test]
    fn an_exit_decision_or_missing_host_terminal_does_not_grant_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let mut intent = sample_intent(root.path());
        mark(root.path(), PLAN, b"unreadable").unwrap();
        assert_eq!(recovery_candidate(root.path(), &intent), Ok(None));
        mark(root.path(), "host-exited", b"first").unwrap();
        intent.accepts_background = false;
        assert_eq!(recovery_candidate(root.path(), &intent), Ok(None));
        intent.accepts_background = true;
        assert!(recovery_candidate(root.path(), &intent).is_err());
    }

    #[test]
    fn acceptance_cannot_be_overwritten_or_authorize_recovery() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(accepted(root.path()), Ok(None));
        mark(root.path(), ACCEPTED, b"41").unwrap();
        assert!(mark(root.path(), ACCEPTED, b"42").is_err());
        assert_eq!(accepted(root.path()), Ok(Some(41)));
        // The observer must not inspect, or fail on, any pre-stop recovery state after acceptance.
        mark(root.path(), PLAN, b"bad").unwrap();
        assert_eq!(recovery_candidate(root.path(), &sample_intent(root.path())), Ok(None));
    }

    #[test]
    fn keeper_must_be_persisted_and_default_diagnostics_correlate_acceptance_and_release() {
        use std::io::{Seek, SeekFrom};
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("keeper")).unwrap();
        assert!(acknowledge_installer(root.path(), "current-id", 42, 43).is_err());
        assert_eq!(accepted(root.path()), Ok(None));
        fs::remove_dir(root.path().join("keeper")).unwrap();

        let mut rendered = tempfile::tempfile().unwrap();
        let output = rendered.try_clone().unwrap();
        let subscriber = tracing_subscriber::fmt().with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || output.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            acknowledge_installer(root.path(), "current-id", 42, 43).unwrap();
            assert_eq!(accepted(root.path()), Ok(Some(42)));
            assert!(optional_file(root.path(), "released").unwrap().is_none());
            release_installer(root.path(), "current-id", 42).unwrap();
        });
        rendered.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        rendered.read_to_string(&mut text).unwrap();
        for event in ["maintenance_installer_accepted", "maintenance_installer_released"] {
            assert!(text.lines().any(|line| line.contains(event) && line.contains("current-id") && line.contains("installer_pid=42")));
        }
    }

    #[test]
    fn matching_copy_checks_middle_bytes_and_length() {
        let a = [1; 16385];
        let mut b = a;
        assert!(files_equal(&a[..], &b[..]).unwrap());
        b[8199] = 2;
        assert!(!files_equal(&a[..], &b[..]).unwrap());
        assert!(!files_equal(&a[..], &b[..1]).unwrap());
        assert!(!files_equal(&a[..1], &a[..]).unwrap());
    }

    #[test]
    fn rollback_marker_blocks_normal_start_from_numbered_runtime() {
        let root = tempfile::tempdir().unwrap();
        let running = root.path().join("JchTools-update-2");
        fs::create_dir(&running).unwrap();
        let rollback = root.path().join(".jchtools-install-rollback");
        fs::create_dir(&rollback).unwrap();
        fs::write(rollback.join("unfinished"), "").unwrap();
        let running = running.canonicalize().unwrap();
        let unregistered = gate_root_with(&running, || Ok(None)).unwrap();
        assert!(require_ready_at(unregistered, &running).is_ok());
        let registered = gate_root_with(&running, || Ok(Some(running.clone()))).unwrap();
        assert!(require_ready_at(registered, &running).unwrap_err().contains("未完成"));
        fs::write(running.join("update-installed"), "").unwrap();
        let root = gate_root(&running).unwrap();
        assert!(require_ready_at(root, &running).is_ok());
        assert!(require_ready_at(root, root).unwrap_err().contains("未完成"));
        assert!(rollback.join("unfinished").is_file());
    }
}
