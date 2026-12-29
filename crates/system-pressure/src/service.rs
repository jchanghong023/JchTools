use crate::{collector, output_path, window::Window, Snapshot};
use fs2::FileExt;
use jchtools_foundation::app_exit::{self, Phase};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{WAIT_FAILED, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
};

const INTERVAL: Duration = Duration::from_secs(2);
const SERVICE_LOCK: &str = "system-pressure-service.lock";
const CONTROL_LOCK: &str = "system-pressure-control.lock";
const READY: &str = "system-pressure.ready";
const ERROR: &str = "system-pressure.error";
const STOP: &str = "system-pressure.stop";
const OUTPUT: &str = "system-pressure.output";
type Result<T> = std::result::Result<T, String>;

fn root(state_dir: impl FnOnce() -> Result<PathBuf>) -> Result<PathBuf> {
    let root = state_dir()?;
    std::fs::create_dir_all(&root)
        .map_err(|error| format!("无法创建系统压力状态目录 {}：{error}", root.display()))?;
    Ok(root)
}

fn lock_file(root: &Path, name: &str) -> Result<File> {
    let path = root.join(name);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("无法打开系统压力锁 {}：{error}", path.display()))
}

fn contended(error: &std::io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn try_service_lock(root: &Path, failure: &str) -> Result<Option<File>> {
    let file = lock_file(root, SERVICE_LOCK)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if contended(&error) => Ok(None),
        Err(error) => Err(format!("{failure}：{error}")),
    }
}

fn active(root: &Path) -> Result<bool> {
    // Windows 读取独占锁覆盖的范围会返回锁冲突；探测本身不申请任何锁。
    let path = root.join(SERVICE_LOCK);
    tracing::debug!(event = "system_pressure_probe_started", path = %path.display(), "查询系统压力后台锁");
    let held = match File::open(&path).and_then(|mut file| file.read(&mut [0])) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) if contended(&error) => true,
        Err(error) => {
            tracing::error!(event = "system_pressure_probe_failed", path = %path.display(), error = %error, "无法查询系统压力后台锁");
            return Err(format!(
                "无法打开系统压力锁或读取其状态 {}：{error}",
                path.display()
            ));
        }
    };
    tracing::debug!(event = "system_pressure_probe_completed", path = %path.display(), held, "已查询系统压力后台锁");
    Ok(held)
}

fn read_if_present(path: &Path) -> Result<Option<String>> {
    tracing::debug!(event = "system_pressure_ipc_read_started", path = %path.display(), "读取后台状态");
    match std::fs::read_to_string(path) {
        Ok(text) => {
            tracing::debug!(event = "system_pressure_ipc_read", path = %path.display(), bytes = text.len(), "已读取后台状态");
            Ok(Some(text))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(event = "system_pressure_ipc_absent", path = %path.display(), "后台状态文件不存在");
            Ok(None)
        }
        Err(error) => {
            tracing::warn!(event = "system_pressure_ipc_read_failed", path = %path.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法读取后台状态");
            Err(format!("无法读取系统压力状态 {}：{error}", path.display()))
        }
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("无法清理系统压力状态 {}：{error}", path.display())),
    }
}

fn publish(root: &Path, name: &str, text: &str) -> Result<()> {
    let pending = root.join(format!("{name}.pending"));
    tracing::debug!(event="system_pressure_ipc_publish_started", path=%root.join(name).display(), bytes=text.len(), "发布后台状态");
    std::fs::write(&pending, text)
        .and_then(|()| std::fs::rename(&pending, root.join(name)))
        .map(|()| { tracing::debug!(event="system_pressure_ipc_published", path=%root.join(name).display(), "后台状态已发布"); })
        .map_err(|error| {
            tracing::warn!(event="system_pressure_ipc_publish_failed", path=%root.join(name).display(), error_type=?error.kind(), error_code=error.raw_os_error(), "发布后台状态失败");
            format!(
                "无法发布系统压力状态 {}：{error}",
                root.join(name).display()
            )
        })
}

fn snapshot(root: &Path) -> Result<Snapshot> {
    let running = active(root)? && read_if_present(&root.join(READY))?.is_some();
    // READY在首次写入结果之后发布，先读READY再读错误和输出路径。
    let error = read_if_present(&root.join(ERROR))?.filter(|text| !text.is_empty());
    let output_path = read_if_present(&root.join(OUTPUT))?;
    Ok(Snapshot {
        running,
        error,
        output_path,
    })
}

/// 查询真实后台状态；不会启动后台或创建输出文件。
pub fn status() -> Result<Snapshot> {
    status_at(&root(jchtools_foundation::app_paths::state_dir)?, output_path)
}

fn status_at(root: &Path, preview: impl FnOnce() -> PathBuf) -> Result<Snapshot> {
    let mut state = snapshot(root)?;
    if !state.running {
        state
            .output_path
            .get_or_insert_with(|| preview().display().to_string());
    }
    Ok(state)
}

const POLL: Duration = Duration::from_millis(50);

trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

struct WallClock;

impl Clock for WallClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

fn control_lock(root: &Path, clock: &impl Clock) -> Result<File> {
    let file = lock_file(root, CONTROL_LOCK)?;
    let deadline = clock.now() + Duration::from_secs(30);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if contended(&error) && clock.now() < deadline => {
                clock.sleep(POLL);
            }
            Err(error) => return Err(format!("无法取得系统压力启停锁：{error}")),
        }
    }
}

trait ServiceChild {
    fn id(&self) -> u32;
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;
    fn abort(&mut self);
}

impl ServiceChild for Child {
    fn id(&self) -> u32 {
        self.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }

    fn abort(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

struct PendingService<C: ServiceChild>(Option<C>);
impl<C: ServiceChild> Drop for PendingService<C> {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            child.abort();
        }
    }
}
impl<C: ServiceChild> PendingService<C> {
    fn confirmed(mut self) {
        drop(self.0.take());
    }
}

/// 手动启动独立后台，完成初始化后返回；running表示后台存活且已就绪，不代表CSV写入正常。
/// 文件占用时仍返回running=true并附error告警，后台继续采样及每2秒重试，解除占用后清除告警。
pub fn start() -> Result<Snapshot> {
    let root = root(jchtools_foundation::app_paths::state_dir)?;
    start_at(
        &root,
        None,
        &WallClock,
        app_exit::paused,
        || app_exit::ControlEndpoint::Background.activate("system-pressure").map(drop),
        |mut command| command.spawn(),
    )
}

fn start_at<C: ServiceChild>(
    root: &Path,
    executable: Option<&Path>,
    clock: &impl Clock,
    paused: impl FnOnce() -> bool,
    activate: impl FnOnce() -> Result<()>,
    spawn: impl FnOnce(Command) -> std::io::Result<C>,
) -> Result<Snapshot> {
    let _control = control_lock(root, clock)?;
    let mut pending = PendingService(None);
    let started = clock.now();
    let mut requested_hosted = false;
    if !active(root)? {
        if paused() {
            return Err("正在退出秒启工具箱，不能启动系统压力记录".into());
        }
        for name in [READY, ERROR, STOP] {
            remove_if_present(&root.join(name))?;
        }
        if let Some(executable) = executable {
            tracing::info!(event="system_pressure_spawn_started", executable=%executable.display(), argument="--system-pressure-service", timeout_ms=20000, "启动系统压力后台");
            let mut command = Command::new(executable);
            command
                .arg("--system-pressure-service")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000);
            let child = spawn(command).map_err(|error| {
                tracing::error!(event="system_pressure_spawn_failed", error_type=?error.kind(), error_code=?error.raw_os_error(), executable=%executable.display(), elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "启动系统压力后台失败");
                format!("无法启动系统压力后台：{error}")
            })?;
            tracing::debug!(
                event = "system_pressure_spawned",
                peer_pid = child.id(),
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "系统压力后台进程已创建"
            );
            pending.0 = Some(child);
        } else {
            activate()?;
            requested_hosted = true;
        }
    }
    let deadline = clock.now() + Duration::from_secs(20);
    loop {
        let current = snapshot(root)?;
        if current.running {
            tracing::info!(event="system_pressure_service_ready", root=%root.display(), output=?current.output_path.as_deref(), elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "系统压力后台已就绪");
            pending.confirmed();
            return Ok(current);
        }
        // 占用告警可能先于READY发布；只有后台退出才把ERROR视为启动失败。
        let exited = match pending.0.as_mut() {
            Some(child) => {
                let pid = child.id();
                let status = child.try_wait().map_err(|error| {
                    tracing::error!(event="system_pressure_wait_failed", peer_pid=pid, error_kind=?error.kind(), error_code=?error.raw_os_error(), elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "查询后台启动结果失败");
                    format!("无法查询系统压力后台启动结果：{error}")
                })?;
                if let Some(status) = status {
                    tracing::error!(event="system_pressure_child_exited", peer_pid=pid, exit_code=?status.code(), success=status.success(), elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "后台就绪前退出");
                    true
                } else {
                    false
                }
            }
            None if requested_hosted => current.error.is_some() && !active(root)?,
            None => !active(root)?,
        };
        if exited {
            tracing::error!(
                event = "system_pressure_service_start_failed",
                reason = "exited_before_ready",
                "后台就绪前退出"
            );
            return Err(snapshot(root)?
                .error
                .unwrap_or_else(|| "系统压力后台在就绪前退出".into()));
        }
        if clock.now() >= deadline {
            tracing::error!(
                event = "system_pressure_service_start_failed",
                reason = "timeout",
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "等待后台就绪超时"
            );
            return Err("等待系统压力后台初始化超时".into());
        }
        clock.sleep(POLL);
    }
}

fn exit_request(phase: Phase, stopping: &AtomicBool) -> Vec<String> {
    match phase {
        Phase::Prepare if !stopping.load(Ordering::Acquire) => {
            return vec!["系统压力记录".into()];
        }
        Phase::Stop => stopping.store(true, Ordering::Release),
        Phase::Prepare | Phase::Cancel => {}
    }
    Vec::new()
}

/// 仅供主程序内部后台模式调用，不依赖 GUI 生命周期。
pub fn serve() -> Result<()> {
    let root = root(jchtools_foundation::app_paths::state_dir)?;
    serve_at(
        &root,
        &output_path(),
        |stopping| app_exit::listen_named_module("系统压力记录", move |phase| Ok(exit_request(phase, &stopping))),
        |root, path, stopping| {
            let mut collector = collector::Collector::new(&collector::WINDOWS);
            record_with(root, path, stopping, &WallClock, || collector.sample())
        },
    )
}

fn serve_at<L>(
    root: &Path,
    output: &Path,
    listen: impl FnOnce(Arc<AtomicBool>) -> Result<L>,
    record: impl FnOnce(&Path, &Path, &AtomicBool) -> Result<()>,
) -> Result<()> {
    use jchtools_foundation::background_runtime::Status;
    let Some(lock) = try_service_lock(root, "无法取得系统压力后台单实例锁")? else {
        publish_status(Status::Unknown, Some("当前用户的压力记录已由其他会话持有"));
        return Ok(());
    };
    publish_status(Status::Starting, None);
    let result = (|| {
        remove_if_present(&root.join(READY))?;
        remove_if_present(&root.join(ERROR))?;
        let stopping = Arc::new(AtomicBool::new(false));
        let _lifetime = listen(Arc::clone(&stopping))?;
        tracing::info!(event = "system_pressure_output_selected", output = %output.display(), "已选定系统压力记录文件");
        // 先回传选定路径，首次写入失败时也能在页面上显示；停止后仍指向保留的 CSV。
        publish(root, OUTPUT, &output.to_string_lossy())?;
        record(root, output, &stopping)
    })();
    // 先撤销就绪，再发布错误；持锁到停止采样、所有输出写入和状态清理完成。
    let cleanup = remove_if_present(&root.join(READY));
    let result = result.and(cleanup);
    if let Err(error) = &result {
        tracing::error!(event = "system_pressure_failed", error = %error, "系统压力记录已停止：{error}");
        publish(root, ERROR, error)
            .map_err(|state_error| format!("{error}；无法保存后台错误：{state_error}"))?;
    } else {
        publish_status(Status::Pending, None);
        tracing::info!(
            event = "system_pressure_stopped",
            "系统压力记录已停止，保留已有CSV"
        );
    }
    drop(lock);
    result
}

fn publish_status(status: jchtools_foundation::background_runtime::Status, reason: Option<&'static str>) {
    jchtools_foundation::background_runtime::publish(
        jchtools_foundation::tool_catalog::CapabilityKey::SystemPressure, status, reason,
    );
}

fn record_with(
    root: &Path,
    path: &Path,
    stopping: &AtomicBool,
    clock: &impl Clock,
    mut next_sample: impl FnMut() -> crate::window::Sample,
) -> Result<()> {
    let mut window = Window::new();
    let origin = clock.now();
    let mut next = origin;
    let mut ready = false;
    let mut retrying = false;
    let stop_path = root.join(STOP);
    loop {
        if stopping.load(Ordering::Acquire)
            || stop_path
                .try_exists()
                .map_err(|error| format!("无法读取系统压力停止请求：{error}"))?
        {
            if retrying {
                let warning = format!(
                    "系统压力记录已停止。文件 {} 被占用或锁定，未补写的样本未保存，已有数据保留。",
                    path.display()
                );
                publish(root, ERROR, &warning)?;
                tracing::warn!(event = "system_pressure_stopped_unsaved", output = %path.display(), "{warning}");
            }
            return Ok(());
        }
        let now = clock.now();
        if now >= next {
            // 首次立即采样；后续无论写入成功或文件占用，都只按真实周期采样一次。
            let sample = next_sample();
            let elapsed = if ready {
                clock.now().duration_since(origin)
            } else {
                Duration::ZERO
            };
            match window.record(elapsed, &sample, path) {
                Ok(()) => {
                    publish_status(jchtools_foundation::background_runtime::Status::Working, None);
                    if retrying {
                        remove_if_present(&root.join(ERROR))?;
                        tracing::info!(
                            event = "system_pressure_recovered",
                            output = %path.display(),
                            "系统压力文件占用已解除，最近20分钟有效样本已补写"
                        );
                        retrying = false;
                    }
                }
                Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                    publish_status(jchtools_foundation::background_runtime::Status::Working, Some("输出文件被占用，仍在采样并等待补写"));
                    if !retrying {
                        let warning = format!(
                            "系统压力文件 {} 被占用或锁定：{error}；后台继续采样，每2秒自动重试，直到文件释放或手动停止",
                            path.display()
                        );
                        publish(root, ERROR, &warning)?;
                        tracing::warn!(
                            event = "system_pressure_retrying",
                            output = %path.display(),
                            error = %error,
                            "{warning}"
                        );
                        retrying = true;
                    }
                }
                Err(error) => {
                    return Err(format!("无法写入系统压力文件 {}：{error}", path.display()));
                }
            }
            if !ready {
                // 初始占用也已完成初始化；先发布告警再READY，启动方据此接管后台。
                publish(root, READY, &std::process::id().to_string())?;
                tracing::info!(event = "system_pressure_started", output = %path.display(), "系统压力记录已开始，每2秒更新最近20分钟数据");
                ready = true;
            }
            next += INTERVAL;
            // 写盘或系统调度超过周期时不突发补采伪造间隔，下一次仍等待真实周期。
            if next <= clock.now() {
                next = clock.now() + INTERVAL;
            }
        } else {
            clock.sleep((next - now).min(POLL));
        }
    }
}

/// 等待后台停止后返回；保留已输出的 CSV。
pub fn stop() -> Result<Snapshot> {
    let root = root(jchtools_foundation::app_paths::state_dir)?;
    stop_at(
        &root,
        &WallClock,
        |pid| app_exit::ControlEndpoint::Background.owns_pid(pid),
        |pid| app_exit::ControlEndpoint::Foreground.owns_pid(pid).then(|| open_service_process(pid)).flatten(),
        |process, remaining| {
            // SAFETY: OwnedHandle 保持有效直到等待完成；采样锁已经释放。
            unsafe { WaitForSingleObject(process.as_raw_handle().cast(), remaining) }
        },
        std::io::Error::last_os_error,
    )
}

fn open_service_process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: 就绪状态来自持有单实例锁的后台；只申请同步等待权限，不终止进程。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: OpenProcess 成功创建的句柄由 OwnedHandle 唯一持有并关闭。
    Some(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
}

fn stop_at(
    root: &Path,
    clock: &impl Clock,
    hosted_pid: impl FnOnce(u32) -> bool,
    open: impl FnOnce(u32) -> Option<OwnedHandle>,
    wait: impl FnOnce(&OwnedHandle, u32) -> u32,
    last_error: impl FnOnce() -> std::io::Error,
) -> Result<Snapshot> {
    let _control = control_lock(root, clock)?;
    if !active(root)? {
        return snapshot(root);
    }
    let pid = read_if_present(&root.join(READY))?
        .and_then(|text| text.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
        .ok_or("无法确认系统压力后台身份，未发送停止请求")?;
    let process = if hosted_pid(pid) {
        None
    } else {
        Some(open(pid).ok_or("系统压力后台不属于当前安装或登录会话，未发送停止请求")?)
    };
    tracing::info!(event="system_pressure_stop_started", path=%root.join(STOP).display(), "发送后台停止请求");
    std::fs::write(root.join(STOP), b"stop").map_err(|error| {
        tracing::error!(event = "system_pressure_stop_failed", stage = "write_stop_request", request_sent = false, error_type = ?error.kind(), error_code = error.raw_os_error(), "无法发送系统压力停止请求");
        format!("无法发送系统压力停止请求：{error}")
    })?;
    let deadline = clock.now() + Duration::from_secs(30);
    let still_active = || {
        active(root).inspect_err(|error| {
        tracing::error!(event = "system_pressure_stop_failed", stage = "query_service_lock", request_sent = true, reason = %error, "无法判断后台是否已经停止");
    })
    };
    while still_active()? {
        if clock.now() >= deadline {
            tracing::error!(
                event = "system_pressure_stop_failed",
                stage = "wait_service_lock",
                request_sent = true,
                reason = "timeout",
                "等待系统压力后台停止超时"
            );
            return Err("等待系统压力后台停止超时".into());
        }
        clock.sleep(POLL);
    }
    if let Some(process) = process {
        let remaining = u32::try_from(deadline.saturating_duration_since(clock.now()).as_millis())
            .unwrap_or(0);
        // 持有进程句柄直到等待结束，避免PID复用。
        let status = wait(&process, remaining);
        if status != WAIT_OBJECT_0 {
            let error_code = (status == WAIT_FAILED).then(|| last_error().raw_os_error()).flatten();
            tracing::error!(
                event = "system_pressure_stop_failed",
                stage = "wait_process_exit",
                request_sent = true,
                wait_result = status,
                error_code,
                "未确认后台进程退出"
            );
            return Err("等待系统压力后台进程退出超时".into());
        }
    }
    remove_if_present(&root.join(STOP))?;
    tracing::info!(event="system_pressure_stop_completed", root=%root.display(), "后台停止已确认");
    snapshot(root)
}

#[cfg(test)]
mod tests;
