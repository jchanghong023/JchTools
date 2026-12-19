use crate::{collector::Collector, output_path, window::Window, Snapshot};
use fs2::FileExt;
use jchtools_foundation::app_exit::{self, Phase};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(2);
const SERVICE_LOCK: &str = "system-pressure-service.lock";
const CONTROL_LOCK: &str = "system-pressure-control.lock";
const READY: &str = "system-pressure.ready";
const ERROR: &str = "system-pressure.error";
const STOP: &str = "system-pressure.stop";
type Result<T> = std::result::Result<T, String>;

fn root() -> Result<PathBuf> {
    let root = jchtools_foundation::xberg_settings::state_dir()?;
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

fn active(root: &Path) -> Result<bool> {
    let file = lock_file(root, SERVICE_LOCK)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(false),
        Err(error) if contended(&error) => Ok(true),
        Err(error) => Err(format!("无法查询系统压力后台锁：{error}")),
    }
}

fn read_if_present(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法读取系统压力状态 {}：{error}", path.display())),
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
    // READY在首次写入结果之后发布，先读READY再读ERROR，避免漏掉初始占用告警。
    let error = read_if_present(&root.join(ERROR))?.filter(|text| !text.is_empty());
    Ok(Snapshot { running, error })
}

pub(crate) fn status() -> Result<Snapshot> {
    snapshot(&root()?)
}

fn control_lock(root: &Path) -> Result<File> {
    let file = lock_file(root, CONTROL_LOCK)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if contended(&error) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("无法取得系统压力启停锁：{error}")),
        }
    }
}

struct PendingService(Option<Child>);
impl Drop for PendingService {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl PendingService {
    fn confirmed(mut self) {
        drop(self.0.take());
    }
}

pub(crate) fn start(executable: Option<PathBuf>) -> Result<Snapshot> {
    use std::os::windows::process::CommandExt;
    let root = root()?;
    let _control = control_lock(&root)?;
    let mut pending = PendingService(None);
    let started = Instant::now();
    let mut requested_hosted = false;
    if !active(&root)? {
        if app_exit::paused() {
            return Err("正在退出秒启工具箱，不能启动系统压力记录".into());
        }
        for name in [READY, ERROR, STOP] {
            remove_if_present(&root.join(name))?;
        }
        if let Some(executable) = executable {
            tracing::info!(event="system_pressure_spawn_started", executable=%executable.display(), argument="--system-pressure-service", timeout_ms=20000, "启动系统压力后台");
            let child = Command::new(&executable)
            .arg("--system-pressure-service")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|error| {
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
            app_exit::ControlEndpoint::Background.activate("system-pressure")?;
            requested_hosted = true;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let current = snapshot(&root)?;
        if current.running {
            tracing::info!(event="system_pressure_service_ready", root=%root.display(), elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "系统压力后台已就绪");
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
            None if requested_hosted => current.error.is_some() && !active(&root)?,
            None => !active(&root)?,
        };
        if exited {
            tracing::error!(
                event = "system_pressure_service_start_failed",
                reason = "exited_before_ready",
                "后台就绪前退出"
            );
            return Err(snapshot(&root)?
                .error
                .unwrap_or_else(|| "系统压力后台在就绪前退出".into()));
        }
        if Instant::now() >= deadline {
            tracing::error!(
                event = "system_pressure_service_start_failed",
                reason = "timeout",
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                "等待后台就绪超时"
            );
            return Err("等待系统压力后台初始化超时".into());
        }
        thread::sleep(Duration::from_millis(50));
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

pub(crate) fn serve() -> Result<()> {
    let root = root()?;
    let lock = lock_file(&root, SERVICE_LOCK)?;
    match FileExt::try_lock_exclusive(&lock) {
        Ok(()) => {}
        Err(error) if contended(&error) => return Ok(()),
        Err(error) => return Err(format!("无法取得系统压力后台单实例锁：{error}")),
    }
    remove_if_present(&root.join(READY))?;
    remove_if_present(&root.join(ERROR))?;
    let stopping = Arc::new(AtomicBool::new(false));
    let exit_stopping = Arc::clone(&stopping);
    let _lifetime = app_exit::listen_module(move |phase| Ok(exit_request(phase, &exit_stopping)))?;
    let result = record(&root, &output_path(), &stopping);
    // 先撤销就绪，再发布错误；持锁到停止采样、所有输出写入和状态清理完成。
    let cleanup = remove_if_present(&root.join(READY));
    let result = result.and(cleanup);
    if let Err(error) = &result {
        tracing::error!(event = "system_pressure_failed", error = %error, "系统压力记录已停止：{error}");
        publish(&root, ERROR, error)
            .map_err(|state_error| format!("{error}；无法保存后台错误：{state_error}"))?;
    } else {
        tracing::info!(
            event = "system_pressure_stopped",
            "系统压力记录已停止，保留已有CSV"
        );
    }
    drop(lock);
    result
}

fn record(root: &Path, path: &Path, stopping: &AtomicBool) -> Result<()> {
    let mut collector = Collector::new();
    let mut window = Window::new();
    let origin = Instant::now();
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
            return Ok(());
        }
        // 首次采样完成后才发布就绪，避免启动方在退出确认期间把初始化误判为超时。
        if ready && app_exit::paused() {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let now = Instant::now();
        if now >= next {
            // 首次立即采样；后续无论写入成功或文件占用，都只按真实周期采样一次。
            let sample = collector.sample();
            let elapsed = if ready {
                origin.elapsed()
            } else {
                Duration::ZERO
            };
            match window.record(elapsed, &sample, path) {
                Ok(()) => {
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
            // 写盘或系统调度超过周期时不突发补采伪造间隔，下一次仍等待真实2秒。
            if next <= Instant::now() {
                next = Instant::now() + INTERVAL;
            }
        } else {
            thread::sleep((next - now).min(Duration::from_millis(50)));
        }
    }
}

pub(crate) fn stop() -> Result<Snapshot> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    let root = root()?;
    let _control = control_lock(&root)?;
    if !active(&root)? {
        return snapshot(&root);
    }
    let process = read_if_present(&root.join(READY))?
        .and_then(|text| text.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
        .filter(|pid| !app_exit::ControlEndpoint::Background.owns_pid(*pid))
        .and_then(|pid| {
            // SAFETY: 就绪状态来自持有单实例锁的后台；只申请同步等待权限，不终止进程。
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                None
            } else {
                // SAFETY: OpenProcess成功创建的句柄由OwnedHandle唯一持有并关闭。
                Some(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
            }
        });
    tracing::info!(event="system_pressure_stop_started", path=%root.join(STOP).display(), "发送后台停止请求");
    std::fs::write(root.join(STOP), b"stop").map_err(|error| {
        tracing::error!(event = "system_pressure_stop_failed", stage = "write_stop_request", request_sent = false, error_type = ?error.kind(), error_code = error.raw_os_error(), "无法发送系统压力停止请求");
        format!("无法发送系统压力停止请求：{error}")
    })?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let still_active = || {
        active(&root).inspect_err(|error| {
        tracing::error!(event = "system_pressure_stop_failed", stage = "query_service_lock", request_sent = true, reason = %error, "无法判断后台是否已经停止");
    })
    };
    while still_active()? {
        if Instant::now() >= deadline {
            tracing::error!(
                event = "system_pressure_stop_failed",
                stage = "wait_service_lock",
                request_sent = true,
                reason = "timeout",
                "等待系统压力后台停止超时"
            );
            return Err("等待系统压力后台停止超时".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    if let Some(process) = process {
        let remaining = u32::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(0);
        // SAFETY: 持有真实进程句柄直到等待结束，避免PID复用；采样锁已确认释放。
        let status = unsafe { WaitForSingleObject(process.as_raw_handle().cast(), remaining) };
        if status != WAIT_OBJECT_0 {
            let error_code = (status == windows_sys::Win32::Foundation::WAIT_FAILED)
                .then(|| std::io::Error::last_os_error().raw_os_error())
                .flatten();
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
    snapshot(&root)
}

#[test]
fn tray_stop_finishes_recording_and_retains_csv() -> Result<()> {
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = temp.path();
    let path = root.join("pressure.csv");
    let stopping = AtomicBool::new(false);

    thread::scope(|scope| {
        let prepare = exit_request(Phase::Prepare, &stopping);
        exit_request(Phase::Cancel, &stopping);
        let (done, result) = std::sync::mpsc::channel();
        let (record_path, record_stopping) = (&path, &stopping);
        let _worker = scope.spawn(move || {
            let _ = done.send(record(root, record_path, record_stopping));
        });
        let before_stop: Result<String> = (|| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while read_if_present(&root.join(READY))?.is_none() {
                if Instant::now() >= deadline {
                    return Err("未写入首个系统压力样本".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
            read_if_present(&path)?.ok_or_else(|| "未写入 CSV".into())
        })();

        exit_request(Phase::Stop, &stopping);
        let finished = result.recv_timeout(Duration::from_secs(1));
        if finished.is_err() {
            // 即使协调停止回归，仍用手动停止路径释放测试线程。
            std::fs::write(root.join(STOP), b"stop").map_err(|e| e.to_string())?;
        }
        finished.map_err(|e| format!("退出后记录后台没有停止：{e}"))??;

        assert_eq!(prepare, ["系统压力记录"]);
        let contents = before_stop?;
        assert!(!contents.is_empty());
        assert!(read_if_present(&path)?.is_some_and(|saved| saved.starts_with(&contents)));
        Ok(())
    })
}
