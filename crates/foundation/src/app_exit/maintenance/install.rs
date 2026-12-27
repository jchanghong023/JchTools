//! 确认安装后的停止策略：先给旧主窗口短时收尾，再用原进程句柄核实退出。
use super::{canonical_dir, error, optional_file, MaintenanceSystem, OwnedHandle, BACKGROUND_EXE, DESKTOP_EXE};
use std::ffi::OsStr;
use std::{fs, io};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::{Registry::RegGetValueW, Threading::GetProcessTimes},
};

pub(super) const PREVIOUS: &str = ".jchtools-previous-runtime";
const LEGACY: &str = "snap-ocr-worker.exe";
const ENGINE: &str = "xberg.exe";
const FOREGROUND_GRACE: Duration = Duration::from_secs(3);
const REAP: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(20);

pub(super) fn verify_registration(system: &impl MaintenanceSystem, root: &Path, running: &Path) -> Result<(), String> {
    let matches_root = || -> Result<bool, String> {
        Ok(system.registered_install_root()?.is_some_and(|registered| canonical_dir(&registered).is_ok_and(|path| path == root)))
    };
    let registered = match system.registered_directory()? {
        Some(registered) => canonical_dir(&registered)? == running
            && (root == running || (running.parent() == Some(root) && super::numbered_directory(running))),
        None => {
            // 旧安装可能只有原生卸载登记，也可能只剩一对同目录的产品映像；
            // 实际程序目录还可能是原安装根下经核实的编号目录。
            let plain = |name: &str| fs::symlink_metadata(running.join(name))
                .is_ok_and(|meta| meta.is_file() && !super::reparse(&meta));
            let layout = root == running
                || (running.parent() == Some(root) && super::numbered_directory(running));
            layout
                && (matches_root()?
                    || (plain(super::DESKTOP_EXE) && (plain(LEGACY) || plain(BACKGROUND_EXE))))
        }
    };
    if !registered { return Err("无法确认待停止后台属于当前用户已登记的安装".into()); }
    Ok(())
}

/// 整套换位不抢占仍在运行的旧后台。标记只读取和消费，不为后台取得任何终止权。
pub(super) fn require_previous_exited<S: MaintenanceSystem>(system: &S, running: &Path) -> Result<(), String> {
    let Some((marker, mut previous)) = previous_marker(running)? else { return Ok(()) };
    let mut directories = Vec::new();
    loop {
        let text = std::str::from_utf8(&previous).map_err(error)?.trim_end_matches(['\r', '\n']);
        let prior = Path::new(text);
        if !prior.is_absolute() { return Err("前一程序目录标记无效".into()); }
        match fs::symlink_metadata(prior) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(error(e)),
            Ok(_) => (),
        }
        let prior = canonical_dir(prior)?;
        if prior == running || directories.contains(&prior) { break; }
        let next = previous_marker(&prior)?;
        directories.push(prior);
        let Some((_, next)) = next else { break };
        previous = next;
    }

    if !directories.is_empty() {
        system.processes(|pid, name| {
            if ![DESKTOP_EXE, BACKGROUND_EXE, LEGACY, ENGINE].iter().any(|expected| named(name, expected)) {
                return Ok(());
            }
            let Some(process) = system.open(pid)? else { return Ok(()) };
            if system.exited(&process, Duration::ZERO)? { return Ok(()); }
            let image = system.image(&process)?;
            let prior = image.parent().is_some_and(|parent| {
                directories.iter().any(|dir| if named(name, ENGINE) {
                    parent.parent() == Some(dir) && parent.file_name().is_some_and(|part| named(part, "xberg"))
                } else {
                    parent == dir
                })
            });
            if prior && image.file_name().is_some_and(|actual| actual.eq_ignore_ascii_case(name))
                && system.process_session(&process)? == system.session()? {
                tracing::info!(event = "maintenance_previous_runtime_still_running", peer_pid = pid, program = %image.display());
                return Err(if named(name, DESKTOP_EXE) {
                    "前一版本主窗口尚未退出，未启动第二个实例"
                } else {
                    "前一版本后台或引擎尚未退出，未启动第二个后台"
                }.into());
            }
            Ok(())
        })?;
    }
    if let Err(reason) = fs::remove_file(&marker) {
        if reason.kind() != io::ErrorKind::NotFound {
            tracing::warn!(event = "maintenance_previous_runtime_marker_retained", %reason);
        }
    }
    Ok(())
}

fn previous_marker(running: &Path) -> Result<Option<(PathBuf, Vec<u8>)>, String> {
    if let Some(value) = optional_file(running, PREVIOUS)? {
        return Ok(Some((running.join(PREVIOUS), value)));
    }
    // 编号目录由安装器切换到新位置；根目录标记覆盖新版目录不可写时的同卷记录。
    if !super::numbered_directory(running) {
        return Ok(None);
    }
    let Some(parent) = running.parent() else { return Ok(None) };
    Ok(optional_file(parent, PREVIOUS)?.map(|value| (parent.join(PREVIOUS), value)))
}

/// 早期版本只有 Inno 的当前用户卸载登记，没有独立的活动目录记录。
pub(super) fn registered_install_root() -> Result<Option<PathBuf>, String> {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}_is1";
    crate::app_paths::installation_value(RegGetValueW, KEY, "InstallLocation")
}

pub(super) fn birth(process: &OwnedHandle) -> Result<u64, String> {
    let empty = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (empty, empty, empty, empty);
    // SAFETY: 进程句柄仍有效，四个时间输出各自可写。
    if unsafe { GetProcessTimes(process.as_raw_handle(), &raw mut created, &raw mut exited, &raw mut kernel, &raw mut user) } == 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

struct Target<P> {
    pid: u32,
    image: PathBuf,
    handle: P,
}

fn named(name: &OsStr, expected: &str) -> bool { name.eq_ignore_ascii_case(expected) }

fn log_unverified(pid: u32, reason: &str) {
    tracing::warn!(event = "maintenance_install_process_unverified", peer_pid = pid,
        reason = %crate::logging::safe_error(reason));
}

struct Scan<P> {
    foreground: Vec<Target<P>>,
    hosts: Vec<Target<P>>,
    engines: Vec<Target<P>>,
    unresolved: bool,
}

fn scan<S: MaintenanceSystem>(system: &S, root: &Path, running: &Path, known_hosts: Option<&[Target<S::Process>]>)
    -> Result<Scan<S::Process>, String> {
    let mut entries = Vec::new();
    system.processes(|pid, name| {
        if named(name, DESKTOP_EXE) || named(name, BACKGROUND_EXE) || named(name, LEGACY) || named(name, ENGINE) {
            entries.push((pid, name.to_owned()));
        }
        Ok(())
    })?;
    let mut scan = Scan { foreground: Vec::new(), hosts: Vec::new(), engines: Vec::new(), unresolved: false };
    let mut engines = Vec::new();
    for (pid, name) in entries {
        let inspected = (|| -> Result<Option<(bool, Target<S::Process>)>, String> {
            let Some(handle) = system.open(pid)? else { return Ok(None) };
            if system.exited(&handle, Duration::ZERO)? { return Ok(None); }
            let image = system.image(&handle)?;
            if image.file_name().is_none_or(|actual| !actual.eq_ignore_ascii_case(&name)) {
                return Ok(None);
            }
            let target = Target { pid, image, handle };
            if named(&name, ENGINE) {
                return Ok(Some((true, target)));
            }
            if !matches!(target.image.parent(), Some(dir) if dir == root || dir == running) {
                return Ok(None);
            }
            if system.process_session(&target.handle)? != system.session()? {
                return Err("该安装的程序映像仍被其他用户或会话使用".into());
            }
            Ok(Some((false, target)))
        })();
        match inspected {
            Ok(Some((true, engine))) => engines.push(engine),
            Ok(Some((false, target))) if named(&name, DESKTOP_EXE) => scan.foreground.push(target),
            Ok(Some((false, host))) => scan.hosts.push(host),
            Ok(None) => (),
            Err(reason) => { log_unverified(pid, &reason); scan.unresolved = true; }
        }
    }
    for engine in engines {
        match engine_owned(system, root, running, &engine, known_hosts.unwrap_or(&scan.hosts)) {
            Ok(true) => scan.engines.push(engine),
            Ok(false) => (),
            Err(reason) => { log_unverified(engine.pid, &reason); scan.unresolved = true; }
        }
    }
    Ok(scan)
}

fn engine_owned<'a, S: MaintenanceSystem>(system: &S, root: &Path, running: &Path, engine: &Target<S::Process>,
    hosts: &'a [Target<S::Process>]) -> Result<bool, String>
where S::Process: 'a {
    let bundled = engine.image.parent().is_some_and(|dir| {
        dir.file_name().is_some_and(|name| named(name, "xberg"))
            && matches!(dir.parent(), Some(parent) if parent == root || parent == running)
    });
    let parent = system.parent(engine.pid);
    if system.exited(&engine.handle, Duration::ZERO)? { return Ok(false); }
    let parent = parent?;
    if let Some(host) = hosts.iter().find(|host| host.pid == parent) {
        // 快照中的父 PID 可能已复用；原宿主必须仍在，且早于本次引擎、同属维护会话。
        if !system.exited(&host.handle, Duration::ZERO)?
            && system.birth(&host.handle)? < system.birth(&engine.handle)?
            && system.process_session(&engine.handle)? == system.session()? {
            return Ok(true);
        }
        return Err("无法确认 Xberg 与原后台进程的归属关系".into());
    }
    if bundled || (system.open(parent)?.is_none() && system.process_session(&engine.handle)? == system.session()?) {
        return Err("Xberg 仍在运行但没有可核实的后台宿主".into());
    }
    Ok(false)
}

fn all_exited<'a, S: MaintenanceSystem>(system: &S, targets: impl Iterator<Item = &'a Target<S::Process>> + Clone,
    deadline: Instant) -> bool
where S::Process: 'a {
    // 所有目标共享一个期限；不为每个进程分别等待，也不把读取失败算作退出。
    loop {
        if targets.clone().all(|target| system.exited(&target.handle, Duration::ZERO) == Ok(true)) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(system.now());
        if remaining.is_zero() { return false; }
        system.wait(TICK.min(remaining));
    }
}

pub(super) fn stop<S: MaintenanceSystem>(system: &S, root: &Path, running: &Path,
    active: impl Fn() -> Result<(), String>, authorize_foreground: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    // 安装确认即授权关闭本安装进程。保留原句柄；不把关闭请求的应答当作进程退出。
    let first = scan(system, root, running, None)?;
    verify_registration(system, root, running)?;
    if !first.foreground.is_empty() {
        active()?;
        if let Err(reason) = authorize_foreground() {
            tracing::warn!(event = "maintenance_foreground_close_receipt_failed",
                reason = %crate::logging::safe_error(&reason));
        }
    }
    let graceful_deadline = system.now() + FOREGROUND_GRACE;
    for target in &first.foreground {
        if system.now() >= graceful_deadline { break; }
        active()?;
        let remaining = graceful_deadline.saturating_duration_since(system.now());
        tracing::info!(event = "maintenance_foreground_close_requested", peer_pid = target.pid,
            program = %target.image.display(), timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
        let directory = target.image.parent().ok_or("无法确认旧主窗口程序目录")?;
        let result = system.close_foreground(directory, target.pid, &target.handle, graceful_deadline, &active);
        match result {
            Ok(()) => tracing::info!(event = "maintenance_foreground_close_sent", peer_pid = target.pid),
            Err(reason) => tracing::warn!(event = "maintenance_foreground_close_unconfirmed",
                peer_pid = target.pid, reason = %crate::logging::safe_error(&reason)),
        }
    }
    let _ = all_exited(system, first.foreground.iter(), graceful_deadline);
    let targets = first.foreground.iter().chain(&first.hosts).chain(&first.engines);
    let force_deadline = system.now() + REAP;
    for target in targets.clone() {
        active()?;
        let terminal = (|| {
            if !system.exited(&target.handle, Duration::ZERO)? && system.now() < force_deadline {
                if super::same_session_image(system, &target.handle)? != target.image {
                    return Err("安装停止前进程映像已变化".into());
                }
                tracing::warn!(event = "maintenance_install_terminate", peer_pid = target.pid, program = %target.image.display());
                system.terminate(target.pid, &target.handle)?;
            }
            Ok::<_, String>(())
        })();
        if let Err(reason) = terminal { log_unverified(target.pid, &reason); }
    }
    let exited = all_exited(system, targets, force_deadline);
    let remaining = scan(system, root, running, Some(&first.hosts))?;
    if !exited || remaining.unresolved || !remaining.foreground.is_empty()
        || !remaining.hosts.is_empty() || !remaining.engines.is_empty() {
        return Err("无法确认本安装原主界面、后台和引擎全部退出，需隔离部署".into());
    }
    // 跨根前序记录只证明应观察的目录，不授予终止旧进程的权限。
    require_previous_exited(system, running)?;
    tracing::info!(event = "maintenance_install_exit_confirmed", foreground = first.foreground.len(),
        background = first.hosts.len(), engines = first.engines.len(), "本安装旧进程已退出");
    Ok(())
}
