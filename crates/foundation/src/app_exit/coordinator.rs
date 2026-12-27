use super::{
    available_bytes, expected_exe, key, message, pipe_name, verified_process, ExitGuard,
    Module, Phase, MODULES, PAUSED,
};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::{
    ffi::OsStringExt,
    fs::OpenOptionsExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, mpsc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_MORE_FILES, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{Pipes::GetNamedPipeServerProcessId, Threading::WaitForSingleObject},
};

trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

trait ExitPipe: Read + Write {
    fn server_pid(&self) -> io::Result<u32>;
    fn available(&self) -> io::Result<usize>;
}

trait ProcessSnapshot {
    fn advance(&mut self, first: bool, entry: &mut PROCESSENTRY32W) -> io::Result<()>;
}

trait ExitSystem: Clock {
    type Process;
    type Pipe: ExitPipe;

    fn snapshot(&self) -> io::Result<impl ProcessSnapshot>;
    fn verified(&self, pid: u32) -> Result<Self::Process, String>;
    fn verified_in(&self, pid: u32, _directory: &Path) -> Result<Option<Self::Process>, String> {
        Ok(self.verified(pid).ok())
    }
    fn open_pipe(&self, name: &str) -> io::Result<Self::Pipe>;
    fn exited(&self, process: &Self::Process, timeout_ms: u32) -> bool;
    fn dispatch_stop(&self, stop: impl FnOnce() + Send + 'static) -> io::Result<()>;
}

struct Windows;

impl Clock for Windows {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

impl ExitPipe for File {
    fn server_pid(&self) -> io::Result<u32> {
        pipe_server_pid(
            |server| {
                // SAFETY: 已连接的管道和有效的输出地址。
                unsafe { GetNamedPipeServerProcessId(self.as_raw_handle(), std::ptr::from_mut(server)) }
            },
            io::Error::last_os_error,
        )
    }

    fn available(&self) -> io::Result<usize> {
        available_bytes(self)
    }
}

fn pipe_server_pid(
    query: impl FnOnce(&mut u32) -> i32,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<u32> {
    let mut server = 0;
    if query(&mut server) == 0 {
        return Err(last_error());
    }
    Ok(server)
}

impl ProcessSnapshot for OwnedHandle {
    fn advance(&mut self, first: bool, entry: &mut PROCESSENTRY32W) -> io::Result<()> {
        advance_process(
            first,
            |first| {
                // SAFETY: 输出结构有效，快照句柄在调用期间保持打开。
                unsafe {
                    if first {
                        Process32FirstW(self.as_raw_handle(), entry)
                    } else {
                        Process32NextW(self.as_raw_handle(), entry)
                    }
                }
            },
            io::Error::last_os_error,
        )
    }
}

fn advance_process(
    first: bool,
    call: impl FnOnce(bool) -> i32,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<()> {
    if call(first) == 0 {
        return Err(last_error());
    }
    Ok(())
}

impl ExitSystem for Windows {
    type Process = OwnedHandle;
    type Pipe = File;

    fn dispatch_stop(&self, stop: impl FnOnce() + Send + 'static) -> io::Result<()> {
        std::thread::Builder::new()
            .name("jchtools-module-stop".into())
            .spawn(stop)
            .map(drop)
    }

    fn snapshot(&self) -> io::Result<impl ProcessSnapshot> {
        // SAFETY: 只读进程快照，不获取终止权限。
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        let raw = snapshot_handle(raw, io::Error::last_os_error)?;
        // SAFETY: 快照句柄只关闭一次。
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn verified(&self, pid: u32) -> Result<Self::Process, String> {
        verified_process(pid, false)
    }

    fn verified_in(&self, pid: u32, directory: &Path) -> Result<Option<Self::Process>, String> {
        super::maintenance::foreground_at(pid, directory)
    }

    fn open_pipe(&self, name: &str) -> io::Result<Self::Pipe> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
    }

    fn exited(&self, process: &Self::Process, timeout_ms: u32) -> bool {
        wait_exited(
            |timeout_ms| {
                // SAFETY: 持有已核验身份且具备同步权限的句柄。
                unsafe { WaitForSingleObject(process.as_raw_handle(), timeout_ms) }
            },
            timeout_ms,
        )
    }
}

fn snapshot_handle(
    raw: HANDLE,
    last_error: impl FnOnce() -> io::Error,
) -> io::Result<HANDLE> {
    if raw == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    Ok(raw)
}

fn wait_exited(wait: impl FnOnce(u32) -> u32, timeout_ms: u32) -> bool {
    wait(timeout_ms) == WAIT_OBJECT_0
}

struct Peer<'a, S: ExitSystem> {
    pid: u32,
    process: S::Process,
    pipe: S::Pipe,
    system: &'a S,
}

impl<S: ExitSystem> Peer<'_, S> {
    fn exited(&self) -> bool {
        self.system.exited(&self.process, 0)
    }

    fn receive(&mut self) -> Result<String, String> {
        self.receive_until(self.system.now() + Duration::from_secs(10))
    }

    fn receive_until(&mut self, deadline: Instant) -> Result<String, String> {
        receive_with(
            self.system,
            deadline,
            |buffer| {
                if self.pipe.available()? == 0 {
                    return Ok(None);
                }
                self.pipe.read(buffer).map(Some)
            },
        )
    }

    fn recheck(&mut self) -> Result<Vec<String>, String> {
        let result = self.pipe.write_all(b"R").map_err(message).and_then(|()| self.receive());
        if self.exited() { return Ok(Vec::new()); }
        labels(&result?).map_err(|error| format!("进程 {}：{error}", self.pid))
    }

    fn decide(&mut self, decision: u8) -> Result<(), String> {
        self.decide_until(decision, self.system.now() + Duration::from_secs(10))
    }

    fn send_decision(&mut self, decision: u8) -> Result<(), String> {
        self.pipe.write_all(&[decision]).map_err(message)
    }

    fn decide_until(&mut self, decision: u8, deadline: Instant) -> Result<(), String> {
        let reply = self.send_decision(decision).and_then(|()| self.receive_until(deadline));
        check_decision(decision, reply, self.exited())
    }
}

fn labels(reply: &str) -> Result<Vec<String>, String> {
    reply.strip_prefix('P')
        .map(|labels| labels.split('\t').filter(|label| !label.is_empty()).map(str::to_owned).collect())
        .ok_or_else(|| reply.trim_start_matches('E').to_owned())
}

fn receive_with(
    clock: &impl Clock,
    deadline: Instant,
    mut read_available: impl FnMut(&mut [u8]) -> io::Result<Option<usize>>,
) -> Result<String, String> {
    let mut bytes = Vec::new();
    let mut buf = [0; 1024];
    loop {
        if let Some(count) = read_available(&mut buf).map_err(message)? {
            bytes.extend_from_slice(&buf[..count]);
            if bytes.len() > 8192 || count == 0 {
                return Err("退出响应无效".into());
            }
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
                return String::from_utf8(bytes).map_err(|_| "退出响应编码无效".into());
            }
        } else if clock.now() >= deadline {
            return Err("等待退出响应超时".into());
        } else {
            clock.sleep(Duration::from_millis(10));
        }
    }
}

fn check_decision(decision: u8, reply: Result<String, String>, exited: bool) -> Result<(), String> {
    if exited {
        return Ok(());
    }
    let reply = reply?;
    if reply.as_bytes() != [decision] {
        return Err(reply.trim_start_matches('E').to_owned());
    }
    Ok(())
}

fn connect<'a, S: ExitSystem>(
    system: &'a S,
    pid: u32,
    key: &str,
    directory: &Path,
) -> Result<Option<Peer<'a, S>>, String> {
    let Some(process) = system.verified_in(pid, directory)? else {
        return Ok(None);
    };
    let name = pipe_name(key, pid);
    let until = system.now() + Duration::from_secs(1);
    let pipe = loop {
        match system.open_pipe(&name) {
            Ok(pipe) => break pipe,
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed())
                    && system.now() < until =>
            {
                system.sleep(Duration::from_millis(10));
            }
            Err(error) => {
                if system.exited(&process, 500) {
                    return Ok(None);
                }
                return Err(format!("进程 {pid} 未提供兼容的退出通道：{error}"));
            }
        }
    };
    if !matches!(pipe.server_pid(), Ok(server) if server == pid) {
        return Err(format!("无法核实进程 {pid} 的退出通道"));
    }
    Ok(Some(Peer {
        pid,
        process,
        pipe,
        system,
    }))
}

fn participants<'a, S: ExitSystem>(
    system: &'a S,
    own_pid: u32,
    key: &str,
    exe: &Path,
) -> Result<Vec<Peer<'a, S>>, String> {
    let name = exe.file_name().ok_or("找不到主程序")?;
    let directory = exe.parent().ok_or("找不到程序目录")?;
    let mut snapshot = system.snapshot().map_err(message)?;
    // SAFETY: 此结构仅含整数及固定数组，按 API 要求设置长度。
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of_val(&entry)).map_err(|e| e.to_string())?;
    let mut peers = Vec::new();
    let mut first = true;
    loop {
        match snapshot.advance(std::mem::replace(&mut first, false), &mut entry) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) => {
                return Ok(peers);
            }
            Err(error) => return Err(message(error)),
        }
        let pid = entry.th32ProcessID;
        if pid == own_pid {
            continue;
        }
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        if OsString::from_wide(&entry.szExeFile[..len]).eq_ignore_ascii_case(name) {
            if let Some(peer) = connect(system, pid, key, directory)? {
                peers.push(peer);
            }
        }
    }
}

pub(super) fn process_entries(visit: impl FnMut(&PROCESSENTRY32W, &OsString) -> Result<(), String>) -> Result<(), String> {
    process_entries_with(&Windows, visit)
}

fn process_entries_with<S: ExitSystem>(
    system: &S,
    mut visit: impl FnMut(&PROCESSENTRY32W, &OsString) -> Result<(), String>,
) -> Result<(), String> {
    let mut snapshot = system.snapshot().map_err(message)?;
    // SAFETY: The snapshot API requires a zeroed structure with its length set.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of_val(&entry) as u32;
    let mut first = true;
    loop {
        match snapshot.advance(std::mem::replace(&mut first, false), &mut entry) {
            Ok(()) => {
                let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                visit(&entry, &OsString::from_wide(&entry.szExeFile[..len]))?;
            }
            Err(error) if error.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) => return Ok(()),
            Err(error) => return Err(message(error)),
        }
    }
}

pub(super) fn parent_process(pid: u32) -> Result<u32, String> {
    parent_process_with(&Windows, pid)
}

fn parent_process_with<S: ExitSystem>(system: &S, pid: u32) -> Result<u32, String> {
    let mut parent = None;
    process_entries_with(system, |entry, _| {
        if entry.th32ProcessID == pid { parent = Some(entry.th32ParentProcessID); }
        Ok(())
    })?;
    parent.ok_or_else(|| "无法确认维护进程的父进程".into())
}

pub(super) fn descends_from(pid: u32, expected: u32) -> Result<bool, String> {
    descends_from_with(&Windows, pid, expected)
}

fn descends_from_with<S: ExitSystem>(system: &S, mut pid: u32, expected: u32) -> Result<bool, String> {
    for _ in 0..4 {
        if pid == expected { return Ok(true); }
        pid = parent_process_with(system, pid)?;
        if pid == 0 { break; }
    }
    Ok(false)
}

struct LocalPreparation {
    modules: Vec<Weak<Module>>,
    restore: bool,
    _exclusive: MutexGuard<'static, ()>,
}

static LOCAL_TRANSACTION: Mutex<()> = Mutex::new(());

static RETRY_GUARD: Mutex<Option<ExitGuard>> = Mutex::new(None);

struct ExitAttempt {
    guard: Option<ExitGuard>,
    committed: bool,
}

impl ExitAttempt {
    fn begin() -> Result<Self, String> {
        let previous = RETRY_GUARD.lock().map_err(|_| "退出恢复状态异常")?.take();
        Ok(Self {
            committed: previous.is_some(),
            guard: Some(match previous {
                Some(guard) => guard,
                None => ExitGuard::acquire()?,
            }),
        })
    }

    fn finish(mut self) -> Result<ExitGuard, String> {
        self.guard.take().ok_or_else(|| "退出保护已释放".into())
    }
}

impl Drop for ExitAttempt {
    fn drop(&mut self) {
        if self.committed && self.guard.is_some() {
            *RETRY_GUARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = self.guard.take();
        }
    }
}

impl LocalPreparation {
    fn begin() -> Result<Self, String> {
        let exclusive = LOCAL_TRANSACTION.lock().map_err(|_| "后台退出事务异常")?;
        let modules = MODULES.lock().map_err(|_| "后台退出登记异常")?;
        Ok(Self {
            modules: modules.clone(),
            restore: !PAUSED.swap(true, Ordering::AcqRel),
            _exclusive: exclusive,
        })
    }

    fn phase(&self, phase: Phase) -> Result<Vec<String>, String> {
        self.collect(|module| module.phase(phase))
    }

    fn seal(&self) -> Result<Vec<String>, String> {
        self.collect(Module::seal)
    }

    fn collect(&self, action: impl Fn(&Module) -> super::Reply) -> Result<Vec<String>, String> {
        let mut labels = Vec::new();
        let mut errors = Vec::new();
        for module in self.modules.iter().filter_map(Weak::upgrade) {
            match action(&module) {
                Ok(result) => labels.extend(result),
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            Ok(labels)
        } else {
            Err(errors.join("；"))
        }
    }

    fn pending(&self) -> bool {
        self.modules.iter().any(|module| module.strong_count() != 0)
    }
}

impl Drop for LocalPreparation {
    fn drop(&mut self) {
        if self.restore {
            let _ = self.phase(Phase::Cancel);
            PAUSED.store(false, Ordering::Release);
        }
    }
}

/// Maintenance is already protected by a gate held by the initiating process.
pub(super) fn settle_idle_modules(
    guard: ExitGuard,
    snapshot: impl FnOnce() -> Result<(), String>,
    engine: impl FnOnce() -> Result<(), String>,
) -> Result<ExitGuard, String> {
    settle_idle_modules_with(&Windows, guard, snapshot, engine)
}

fn settle_idle_modules_with(
    clock: &impl Clock,
    guard: ExitGuard,
    snapshot: impl FnOnce() -> Result<(), String>,
    engine: impl FnOnce() -> Result<(), String>,
) -> Result<ExitGuard, String> {
    let mut modules = LocalPreparation::begin()?;
    require_idle(&modules)?;
    snapshot()?;
    // Stop the verified idle engine first. A rejected engine request must not stop modules.
    engine()?;
    modules.restore = false;
    let result = modules.phase(Phase::Stop).and_then(|_| wait_modules(clock, &modules));
    if let Err(reason) = result {
        *RETRY_GUARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(guard);
        return Err(format!("{reason}；未交付维护权限，请从托盘重新退出"));
    }
    Ok(guard)
}

fn wait_modules(clock: &impl Clock, modules: &LocalPreparation) -> Result<(), String> {
    let deadline = clock.now() + Duration::from_secs(10);
    while modules.pending() {
        if clock.now() >= deadline { return Err("后台模块尚未退出".into()); }
        clock.sleep(Duration::from_millis(30));
    }
    Ok(())
}

/// 安装已确认，不经空闲确认再次询问；只通知仍是原实例的旧窗口。
pub(super) fn request_install_close(
    directory: &Path,
    pid: u32,
    original: &OwnedHandle,
    deadline: Instant,
    active: &impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    request_install_close_with(&Windows, &super::key_at(directory)?, directory, pid, original, deadline, active)
}

fn request_install_close_with<S: ExitSystem>(
    system: &S,
    key: &str,
    directory: &Path,
    pid: u32,
    original: &S::Process,
    deadline: Instant,
    active: &impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let Some(mut peer) = connect(system, pid, key, directory)? else {
        return Ok(());
    };
    if system.exited(original, 0) {
        return Ok(());
    }
    let reply = peer.receive_until(deadline);
    if system.exited(original, 0) {
        return Ok(());
    }
    let reply = reply?;
    if !reply.starts_with('P') {
        return Err(reply.trim_start_matches('E').to_owned());
    }
    active()?;
    // 原进程可能在连接或等待应答时退出。验证通过的连接不会改投复用此 PID 的进程。
    if system.exited(original, 0) {
        return Ok(());
    }
    if system.now() >= deadline {
        return Err("旧主窗口关闭请求已超时".into());
    }
    peer.decide_until(b'S', deadline)
}

/// Freeze the other foreground windows during the same idle decision.
pub(super) fn idle_windows(
    directory: &Path,
    verify_active: impl Fn() -> Result<(), String>,
    stop_background: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    idle_windows_with(&Windows, std::process::id(), &super::key_at(directory)?,
        &directory.join(crate::app_identity::DESKTOP_EXE), verify_active, stop_background)
}

fn idle_windows_with(
    system: &impl ExitSystem,
    own_pid: u32,
    key: &str,
    executable: &Path,
    verify_active: impl Fn() -> Result<(), String>,
    stop_background: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut peers = participants(system, own_pid, key, executable)?;
    for peer in &mut peers {
        let response = peer.receive();
        if peer.exited() {
            continue;
        }
        let response = response?;
        if response != "P" {
            return Err(format!("主窗口 {} 尚未确认空闲：{}", peer.pid, response.trim_start_matches(['P', 'E'])));
        }
    }
    for peer in &mut peers {
        if !peer.exited() && !peer.recheck()?.is_empty() {
            return Err(format!("主窗口 {} 新增任务；停止后请手动重试安装", peer.pid));
        }
    }
    verify_active()?;
    stop_background()?;
    verify_active()?;
    for peer in &mut peers {
        if !peer.exited() {
            if !peer.recheck()?.is_empty() {
                return Err(format!("主窗口 {} 新增任务；停止后请手动重试安装", peer.pid));
            }
            peer.decide(b'S')?;
        }
    }
    let deadline = system.now() + Duration::from_secs(10);
    while let Some(peer) = peers.iter().find(|peer| !peer.exited()) {
        if system.now() >= deadline { return Err(format!("主窗口 {} 尚未确认退出", peer.pid)); }
        system.sleep(Duration::from_millis(30));
    }
    Ok(())
}

fn require_idle(modules: &LocalPreparation) -> Result<(), String> {
    // 维护检查后直接交接，不再弹出确认；取快照时就要暂停新一轮调度。
    let busy = modules.seal()?;
    if busy.is_empty() {
        Ok(())
    } else {
        Err(format!("后台仍在执行：{}；请等待后重试", busy.join("、")))
    }
}

pub fn coordinate(
    local: Vec<String>,
    confirm: impl FnOnce(&[String]) -> bool,
    waiting: impl FnOnce(),
) -> Result<Option<ExitGuard>, String> {
    coordinate_checked(|| Ok(local), confirm, waiting)
}

/// 托盘工作线程执行。先暂停接单再查询在途任务；未提交时恢复原来状态。
pub fn coordinate_checked(
    local: impl FnOnce() -> Result<Vec<String>, String>,
    confirm: impl FnOnce(&[String]) -> bool,
    waiting: impl FnOnce(),
) -> Result<Option<ExitGuard>, String> {
    coordinate_with(
        &Windows,
        || Ok((std::process::id(), key()?, expected_exe(false)?)),
        local,
        confirm,
        waiting,
        |_| {},
    )
}

pub fn coordinate_progress(
    local: impl FnOnce() -> Result<Vec<String>, String>,
    confirm: impl FnOnce(&[String]) -> bool,
    waiting: impl FnOnce(),
    progress: impl FnMut(String),
) -> Result<Option<ExitGuard>, String> {
    coordinate_with(
        &Windows,
        || Ok((std::process::id(), key()?, expected_exe(false)?)),
        local,
        confirm,
        waiting,
        progress,
    )
}

fn coordinate_with(
    system: &impl ExitSystem,
    installation: impl FnOnce() -> Result<(u32, String, PathBuf), String>,
    local: impl FnOnce() -> Result<Vec<String>, String>,
    confirm: impl FnOnce(&[String]) -> bool,
    waiting: impl FnOnce(),
    progress: impl FnMut(String),
) -> Result<Option<ExitGuard>, String> {
    let mut attempt = ExitAttempt::begin()?;
    let mut modules = LocalPreparation::begin()?;
    let mut local = local()?;
    local.extend(modules.phase(Phase::Prepare)?);
    let (own_pid, key, exe) = installation()?;
    let mut peers = Vec::new();
    for mut peer in participants(system, own_pid, &key, &exe)? {
        let response = peer.receive();
        if peer.exited() {
            continue;
        }
        let reply = response.map_err(|e| format!("进程 {}：{e}", peer.pid))?;
        if reply == "B" {
            continue;
        }
        local.extend(labels(&reply).map_err(|error| format!("进程 {}：{error}", peer.pid))?);
        peers.push(peer);
    }
    local.sort_unstable();
    local.dedup();
    tracing::info!(
        participants = peers.len(),
        tasks = local.len(),
        "整应用退出预检完成"
    );
    if !local.is_empty() && !confirm(&local) {
        for peer in &mut peers {
            peer.decide(b'C')?;
        }
        tracing::info!("用户取消退出");
        return Ok(None);
    }
    let mut refreshed = modules.seal()?;
    for peer in &mut peers {
        if !peer.exited() {
            refreshed.extend(peer.recheck()?);
        }
    }
    refreshed.retain(|label| local.binary_search(label).is_err());
    if !refreshed.is_empty() {
        refreshed.sort_unstable();
        refreshed.dedup();
        tracing::warn!(event = "app_exit_activity_changed", "确认期间出现未授权停止的任务");
        return Err(format!(
            "确认期间出现新的任务：{}；未停止任务，请从托盘重新发起退出",
            refreshed.join("、")
        ));
    }
    waiting();
    modules.restore = false;
    attempt.committed = true;
    drain_committed(system, &modules, &mut peers, progress)?;
    tracing::info!("窗口和独立后台已结束");
    attempt.finish().map(Some)
}

fn drain_committed<S: ExitSystem>(
    system: &S,
    modules: &LocalPreparation,
    peers: &mut [Peer<'_, S>],
    mut progress: impl FnMut(String),
) -> Result<(), String> {
    let now = system.now();
    let mut acknowledgements = Vec::with_capacity(peers.len());
    let mut peer_errors = Vec::new();
    for (index, peer) in peers.iter_mut().enumerate().filter(|(_, peer)| !peer.exited()) {
        match peer.send_decision(b'S') {
            Ok(()) => acknowledgements.push(index),
            Err(error) if !peer.exited() => peer_errors.push(format!("进程 {}：{error}", peer.pid)),
            Err(_) => {}
        }
    }
    let mut stopping = Vec::new();
    let mut errors = Vec::new();
    for weak in &modules.modules {
        let Some(module) = weak.upgrade() else { continue };
        let name = module.name;
        let (tx, rx) = mpsc::sync_channel(1);
        let span = tracing::Span::current();
        match system.dispatch_stop(move || {
            let _entered = span.enter();
            let result = module.phase(Phase::Stop).map(drop);
            drop(module);
            let _ = tx.send(result);
        }) {
            Ok(()) => stopping.push((name, rx)),
            Err(error) => errors.push(format!("{name}：无法发送停止请求：{error}")),
        }
    }
    // All decisions have been dispatched before any potentially slow acknowledgement.
    let pending = pending_summary(modules, peers, &stopping, true);
    if !pending.is_empty() {
        progress(format!("已请求停止，正在收尾：{pending}"));
    }
    for index in acknowledgements {
        let peer = &mut peers[index];
        let reply = peer.receive_until(now + Duration::from_secs(10));
        if let Err(error) = check_decision(b'S', reply, peer.exited()) {
            peer_errors.push(format!("进程 {}：{error}", peer.pid));
        }
    }
    let deadline = now + Duration::from_secs(30);
    let mut last = String::new();
    loop {
        stopping.retain(|(name, reply)| match reply.try_recv() {
            Ok(Ok(())) => false,
            Ok(Err(error)) => {
                errors.push(error);
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                errors.push(format!("{name}：停止线程未确认结果"));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
        });
        if !errors.is_empty() || !peer_errors.is_empty() {
            errors.extend(peer_errors);
            return Err(errors.join("；"));
        }
        let pending = pending_summary(modules, peers, &stopping, false);
        if pending.is_empty() {
            return Ok(());
        }
        if system.now() >= deadline {
            return Err(format!("仍在安全收尾：{pending}；请稍后从托盘重试"));
        }
        if pending != last {
            progress(format!("正在安全收尾：{pending}"));
            last = pending;
        }
        system.sleep(Duration::from_millis(30));
    }
}

fn pending_summary<S: ExitSystem>(
    modules: &LocalPreparation,
    peers: &[Peer<'_, S>],
    stopping: &[(&str, mpsc::Receiver<Result<(), String>>)],
    awaiting_ack: bool,
) -> String {
    let mut pending = Vec::new();
    for peer in peers.iter().filter(|peer| !peer.exited()) {
        let stage = if awaiting_ack { "等待停止回执" } else { "等待进程结束" };
        pending.push(format!("主窗口进程 {}（{stage}）", peer.pid));
    }
    for (name, _) in stopping {
        pending.push(format!("{name}（执行停止）"));
    }
    for module in modules.modules.iter().filter_map(Weak::upgrade) {
        if !stopping.iter().any(|(name, _)| *name == module.name) {
            pending.push(format!("{}（等待资源释放）", module.name));
        }
    }
    pending.sort_unstable();
    pending.dedup();
    pending.join("、")
}

#[cfg(test)]
mod tests;
