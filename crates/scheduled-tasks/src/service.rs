use crate::{runner, storage};
use fs2::FileExt;
#[cfg(windows)]
use jchtools_foundation::app_exit::{self, Phase};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::sync::mpsc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, String>;

pub(crate) fn root() -> Result<PathBuf> {
    let path = storage::state_dir()?;
    std::fs::create_dir_all(&path).map_err(|_| "无法创建定时任务状态目录")?;
    Ok(path)
}

fn lock_file(name: &str) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root()?.join(name))
        .map_err(|_| "无法打开定时任务后台锁".into())
}

fn contended(error: &std::io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn control_lock() -> Result<File> {
    control_lock_for(Duration::from_secs(30))
}

fn control_lock_for(wait: Duration) -> Result<File> {
    let file = lock_file("scheduled-tasks-control.lock")?;
    let deadline = Instant::now() + wait;
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if contended(&error) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return Err("无法取得定时任务后台维护锁".into()),
        }
    }
}

pub(crate) fn status() -> Result<(bool, Option<u32>)> {
    let file = lock_file("scheduled-tasks-service.lock")?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok((false, None)),
        Err(error) if contended(&error) => {
            let pid = std::fs::read_to_string(root()?.join("scheduled-tasks-service.pid"))
                .ok()
                .and_then(|text| text.parse::<u32>().ok())
                .filter(|id| *id != 0);
            Ok((true, pid))
        }
        Err(_) => Err("无法读取定时任务后台状态".into()),
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法清理定时任务后台状态".into()),
    }
}

#[cfg(not(windows))]
struct PendingService(Option<std::process::Child>);

#[cfg(not(windows))]
impl Drop for PendingService {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(not(windows))]
impl PendingService {
    fn confirmed(mut self) {
        drop(self.0.take());
    }
}

#[cfg(not(windows))]
pub(crate) fn ensure_started(executable: PathBuf) -> Result<()> {
    let _control = control_lock()?;
    if !status()?.0 {
        let root = root()?;
        remove_if_present(&root.join("scheduled-tasks-service.stop"))?;
        remove_if_present(&root.join("scheduled-tasks-service.pid"))?;
        let request_id = jchtools_foundation::logging::new_operation_id();
        tracing::info!(event = "scheduled_service_spawn_started", %request_id, attempt = 1, executable = %executable.display(), argument = "--scheduled-tasks-service", timeout_seconds = 15, "启动定时任务后台");
        let mut command = Command::new(executable);
        command
            .arg("--scheduled-tasks-service")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let spawned = command.spawn().map_err(|error| {
            tracing::error!(event = "scheduled_service_spawn_failed", %request_id, attempt = 1, error_kind = ?error.kind(), error_code = error.raw_os_error(), "定时任务后台进程创建失败");
            "无法启动定时任务后台"
        })?;
        tracing::debug!(event = "scheduled_service_spawned", %request_id, attempt = 1, peer_pid = spawned.id(), "定时任务后台进程已创建");
        let mut child = PendingService(Some(spawned));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let (running, pid) = status()?;
            if running && pid.is_some() {
                tracing::info!(event = "scheduled_service_ready", %request_id, attempt = 1, peer_pid = ?pid, "定时任务后台已就绪");
                break;
            }
            if child
                .0
                .as_mut()
                .ok_or("无法查询定时任务后台启动状态")?
                .try_wait()
                .map_err(|_| "无法查询定时任务后台启动状态")?
                .is_some()
            {
                tracing::error!(event = "scheduled_service_start_failed", %request_id, attempt = 1, stage = "early_exit", "定时任务后台提前退出");
                return Err("定时任务后台启动失败".into());
            }
            if Instant::now() >= deadline {
                tracing::error!(event = "scheduled_service_start_failed", %request_id, attempt = 1, stage = "timeout", "等待定时任务后台超时");
                return Err("等待定时任务后台启动超时".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        child.confirmed();
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn ensure_hosted() -> Result<()> {
    ensure_hosted_with(
        || {
            app_exit::ControlEndpoint::Background
                .activate("scheduled-tasks")
                .map(|_| ())
        },
        Duration::from_secs(15),
    )
}

#[cfg(windows)]
fn ensure_hosted_with(activate: impl FnOnce() -> Result<()>, wait: Duration) -> Result<()> {
    let _control = control_lock()?;
    if !status()?.0 {
        let root = root()?;
        remove_if_present(&root.join("scheduled-tasks-service.stop"))?;
        remove_if_present(&root.join("scheduled-tasks-service.pid"))?;
        activate()?;
    }
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if matches!(status()?, (true, Some(_))) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("等待定时任务后台启动超时".into())
}

struct Worker {
    handle: thread::JoinHandle<Option<runner::Completion>>,
    #[cfg(windows)]
    name: String,
    #[cfg(windows)]
    run_id: i64,
}

impl Worker {
    fn dispatch(start: storage::Start, shutdown: &Arc<AtomicBool>) -> Self {
        let shutdown = Arc::clone(shutdown);
        #[cfg(windows)]
        let name = start.task.name.clone();
        #[cfg(windows)]
        let run_id = start.run_id;
        Self {
            handle: thread::spawn(move || runner::execute(start, &shutdown)),
            #[cfg(windows)]
            name,
            #[cfg(windows)]
            run_id,
        }
    }

    fn join(self) -> Option<runner::Completion> {
        self.handle.join().ok().flatten()
    }
}

pub(crate) fn retry_completions(pending: &mut Vec<runner::Completion>) {
    pending.retain(|item| item.persist().is_err());
}

#[cfg(windows)]
type PrepareRequests = mpsc::Receiver<mpsc::Sender<Vec<String>>>;

#[cfg(windows)]
fn exit_listener(
    shutdown: &Arc<AtomicBool>,
    sealed: Arc<AtomicBool>,
) -> (
    PrepareRequests,
    impl Fn(Phase) -> Result<Vec<String>> + Send + Sync + 'static,
    impl Fn() -> Result<Vec<String>> + Send + Sync + 'static,
) {
    let (request, prepare) = mpsc::channel::<mpsc::Sender<Vec<String>>>();
    let snapshot = {
        let shutdown = Arc::clone(shutdown);
        move || {
            if shutdown.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            let (reply, labels) = mpsc::channel();
            match request
                .send(reply)
                .ok()
                .and_then(|()| labels.recv_timeout(Duration::from_secs(5)).ok())
            {
                Some(labels) => Ok(labels),
                None if shutdown.load(Ordering::Relaxed) => Ok(Vec::new()),
                None => Err("定时任务后台无法报告执行状态".into()),
            }
        }
    };
    let handle = {
        let (shutdown, sealed, snapshot) = (Arc::clone(shutdown), Arc::clone(&sealed), snapshot.clone());
        move |phase| match phase {
            Phase::Prepare => snapshot(),
            Phase::Cancel => {
                sealed.store(false, Ordering::Release);
                Ok(Vec::new())
            }
            Phase::Stop => {
                shutdown.store(true, Ordering::Relaxed);
                Ok(Vec::new())
            }
        }
    };
    let seal = move || {
        // The dispatch thread includes a batch already being claimed, then stops claiming.
        sealed.store(true, Ordering::Release);
        snapshot()
    };
    (prepare, handle, seal)
}

#[cfg(windows)]
trait ServiceHost {
    type Subscription;
    fn protect(&self) -> Result<()>;
    fn subscribe(
        &self,
        handler: impl Fn(Phase) -> Result<Vec<String>> + Send + Sync + 'static,
        seal: impl Fn() -> Result<Vec<String>> + Send + Sync + 'static,
    ) -> Result<Self::Subscription>;
    fn lifetime_lock(&self) -> Option<&std::sync::OnceLock<File>>;
}

#[cfg(windows)]
struct NativeHost;

#[cfg(windows)]
impl ServiceHost for NativeHost {
    type Subscription = app_exit::ModuleLifetime;

    fn protect(&self) -> Result<()> {
        jchtools_foundation::process_job::protect_child_tree()
    }

    fn subscribe(
        &self,
        handler: impl Fn(Phase) -> Result<Vec<String>> + Send + Sync + 'static,
        seal: impl Fn() -> Result<Vec<String>> + Send + Sync + 'static,
    ) -> Result<Self::Subscription> {
        app_exit::listen_sealed_module("定时任务", handler, seal)
    }

    fn lifetime_lock(&self) -> Option<&std::sync::OnceLock<File>> {
        static PROCESS_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();
        (!app_exit::hosting_modules()).then_some(&PROCESS_LOCK)
    }

}

#[cfg(windows)]
fn publish_status(status: jchtools_foundation::background_runtime::Status, reason: Option<&'static str>) {
    jchtools_foundation::background_runtime::publish(
        jchtools_foundation::tool_catalog::CapabilityKey::ScheduledTasks, status, reason,
    );
}

pub(crate) fn serve() -> Result<()> {
    serve_with(
        #[cfg(windows)]
        &NativeHost,
    )
}

fn serve_with(#[cfg(windows)] host: &impl ServiceHost) -> Result<()> {
    storage::data_dir()?;
    let lock = lock_file("scheduled-tasks-service.lock")?;
    let acquired = FileExt::try_lock_exclusive(&lock).or_else(|error| {
        if !contended(&error) {
            return Err(error);
        }
        // A status probe may have held the lease only while checking it.
        thread::sleep(Duration::from_millis(50));
        FileExt::try_lock_exclusive(&lock)
    });
    match acquired {
        Ok(()) => {}
        Err(error) if contended(&error) => {
            #[cfg(windows)]
            publish_status(jchtools_foundation::background_runtime::Status::Unknown, Some("当前用户的调度已由其他会话持有"));
            return Ok(());
        }
        Err(_) => return Err("无法取得定时任务后台单实例锁".into()),
    }
    #[cfg(windows)]
    host.protect().inspect_err(|_| {
        tracing::error!(
            event = "scheduled_service_failed",
            stage = "process_job",
            category = "process",
            "定时任务后台进程组初始化失败"
        );
    })?;
    let root = root()?;
    remove_if_present(&root.join("scheduled-tasks-service.pid"))?;
    #[cfg(windows)]
    {
        publish_status(jchtools_foundation::background_runtime::Status::Starting, None);
        // 统一后台直接取得业务租约，不经 GUI 的旧启动准备。
        remove_if_present(&root.join("scheduled-tasks-service.stop"))?;
    }
    storage::recover()?;
    let update = update_request(&root, std::process::id());
    remove_if_present(&update)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let sealed = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let (prepare, _lifetime) = {
        let (prepare, handle, seal) = exit_listener(&shutdown, Arc::clone(&sealed));
        (prepare, host.subscribe(handle, seal)?)
    };
    std::fs::write(
        root.join("scheduled-tasks-service.pid"),
        std::process::id().to_string(),
    )
    .map_err(|_| "无法发布定时任务后台进程身份")?;
    // The internal mode returns directly to main; retain the lock until process exit.
    #[cfg(windows)]
    let _lock = if let Some(lifetime) = host.lifetime_lock() {
        lifetime.set(lock).map_err(|_| "定时任务后台锁已登记")?;
        None
    } else {
        Some(lock)
    };
    #[cfg(not(windows))]
    let _lock = lock;
    tracing::info!(
        event = "scheduled_service_started",
        category = "start",
        "定时任务后台开始运行"
    );
    #[cfg(windows)]
    let _attached = jchtools_foundation::background_runtime::attach(
        jchtools_foundation::tool_catalog::CapabilityKey::ScheduledTasks,
    );
    #[cfg(windows)]
    publish_status(jchtools_foundation::background_runtime::Status::Ready, None);
    run(
        &root,
        &update,
        &shutdown,
        #[cfg(windows)]
        prepare,
        #[cfg(windows)]
        || sealed.load(Ordering::Acquire),
        Worker::dispatch,
    );
    tracing::info!(
        event = "scheduled_service_stopped",
        category = "stopped",
        "定时任务后台已停止"
    );
    #[cfg(windows)]
    publish_status(jchtools_foundation::background_runtime::Status::Pending, None);
    Ok(())
}

fn run(
    root: &Path,
    update: &Path,
    shutdown: &Arc<AtomicBool>,
    #[cfg(windows)] prepare: PrepareRequests,
    #[cfg(windows)] paused: impl Fn() -> bool,
    start_worker: impl Fn(storage::Start, &Arc<AtomicBool>) -> Worker,
) {
    let mut workers: Vec<Worker> = Vec::new();
    let mut pending = Vec::new();
    let mut next_retry = Instant::now();
    #[cfg(windows)]
    let mut exceed = crate::exceed::Monitor::default();
    let mut db = storage::PollDb::default();
    let mut last_poll_error: Option<Instant> = None;
    let stop = root.join("scheduled-tasks-service.stop");
    let mut check_update = Instant::now();
    while !shutdown.load(Ordering::Relaxed) && !stop.exists() {
        // 预检前先接管已结束的线程；未接管的即使刚结束也不能当作空闲。
        let mut index = 0;
        while index < workers.len() {
            if workers[index].handle.is_finished() {
                pending.extend(workers.swap_remove(index).join());
            } else {
                index += 1;
            }
        }
        #[cfg(windows)]
        if let Ok(reply) = prepare.try_recv() {
            let labels = workers
                .iter()
                .map(|worker| format!("定时任务：{}（执行 #{}）", worker.name, worker.run_id))
                .chain(pending.iter().map(runner::Completion::pending_label))
                .collect();
            let _ = reply.send(labels);
        }

        if !pending.is_empty() && Instant::now() >= next_retry {
            retry_completions(&mut pending);
            next_retry = Instant::now() + Duration::from_secs(1);
        }

        // 在认领下一轮工作之前判断，不能由安装器先查询空闲再发送无条件停止。
        if Instant::now() >= check_update {
            check_update = Instant::now() + Duration::from_millis(500);
            if update.exists() {
                if workers.is_empty() && pending.is_empty() {
                    break;
                }
                if remove_if_present(update).is_err() {
                    tracing::warn!(
                        event = "scheduled_update_refusal_failed",
                        "无法回复安装维护请求"
                    );
                }
            }
        }
        #[cfg(windows)]
        let dispatch = !paused() && !shutdown.load(Ordering::Relaxed);
        #[cfg(not(windows))]
        let dispatch = true;

        if dispatch {
            #[cfg(windows)]
            exceed.poll();
            match db.poll() {
                Ok(starts) => {
                    last_poll_error = None;
                    for start in starts {
                        workers.push(start_worker(start, shutdown));
                    }
                }
                Err(_) => {
                    if last_poll_error.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
                        tracing::warn!(
                            event = "scheduled_service_poll_failed",
                            stage = "poll",
                            category = "database",
                            "定时任务调度查询失败"
                        );
                        last_poll_error = Some(Instant::now());
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            use jchtools_foundation::background_runtime::Status;
            let (status, reason) = if !workers.is_empty() {
                (Status::Working, None)
            } else if !pending.is_empty() {
                (Status::Failed, Some("定时任务执行已结束，正在重试保存结果"))
            } else if last_poll_error.is_some() {
                (Status::Failed, Some("无法读取定时任务调度"))
            } else {
                (Status::Ready, None)
            };
            publish_status(status, reason);
        }
        thread::sleep(Duration::from_millis(50));
    }
    #[cfg(windows)]
    publish_status(jchtools_foundation::background_runtime::Status::Stopping, None);
    shutdown.store(true, Ordering::Relaxed);
    #[cfg(windows)]
    drop(prepare);
    for worker in workers {
        pending.extend(worker.join());
    }
    let mut reported = false;
    while !pending.is_empty() {
        retry_completions(&mut pending);
        if pending.is_empty() || storage::save_pending_results(&pending).is_ok() {
            break;
        }
        // 两个落点都不可写时保留模块租约，由统一退出协调器有界等待并提示重试。
        if !reported {
            tracing::error!(
                event = "scheduled_results_stage_failed", count = pending.len(),
                "数据库和暂存文件均不可写，暂停退出并重试保存结果"
            );
            #[cfg(windows)]
            publish_status(
                jchtools_foundation::background_runtime::Status::Failed,
                Some("执行结果无法保存，请检查状态目录权限和磁盘空间后重试退出"),
            );
            reported = true;
        }
        thread::sleep(Duration::from_secs(1));
    }
    if storage::discard_manual().is_err() {
        tracing::warn!(event = "scheduled_discard_manual_failed", "未能清除待执行请求；下次恢复时作废");
    }
}

#[cfg(windows)]
fn process_handle(pid: u32) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
    // SAFETY: the PID is published by the lock-holding service; only synchronization is requested.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return Err("无法打开定时任务后台退出等待句柄".into());
    }
    // SAFETY: OpenProcess returned a valid owned handle.
    Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle.cast()) })
}

fn update_request(root: &Path, pid: u32) -> PathBuf {
    root.join(format!("scheduled-tasks-service.{pid}.update"))
}

/// 更新专用请求与旧版强制停止标记分离。旧服务不识别时拒绝继续安装。
pub(crate) fn stop_if_idle(expected: u32) -> Result<()> {
    stop_if_idle_for(expected, Duration::from_secs(5))
}

fn stop_if_idle_for(expected: u32, wait: Duration) -> Result<()> {
    stop_if_idle_with(expected, wait, status)
}

fn stop_if_idle_with(
    expected: u32,
    wait: Duration,
    service_status: impl Fn() -> Result<(bool, Option<u32>)>,
) -> Result<()> {
    let _control = control_lock()?;
    match service_status()? {
        (false, _) => return Ok(()),
        (true, Some(pid)) if pid == expected => (),
        _ => return Err("无法确认定时任务后台属于本次安装".into()),
    }
    let request = update_request(&root()?, expected);
    File::create_new(&request).map_err(|_| "无法请求定时任务后台空闲退出")?;
    let deadline = Instant::now() + wait;
    let result = loop {
        match service_status() {
            Ok((false, _)) => break Ok(()),
            Ok((true, Some(pid))) if pid == expected => (),
            _ => break Err("定时任务后台身份已变化".into()),
        }
        if !request.exists() {
            break Err("定时任务正在运行，请稍后安装".into());
        }
        if Instant::now() >= deadline {
            break Err("定时任务后台未确认空闲退出".into());
        }
        thread::sleep(Duration::from_millis(50));
    };
    remove_if_present(&request)?;
    result
}

pub(crate) fn stop_service() -> Result<()> {
    #[cfg(windows)]
    return stop_service_with(
        process_handle,
        |pid| app_exit::ControlEndpoint::Background.owns_pid(pid),
        |process| {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
            };
            // SAFETY: the owned synchronization handle remains valid for the entire wait.
            (unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 30_000) })
                == WAIT_OBJECT_0
        },
        Duration::from_secs(30),
    );
    #[cfg(not(windows))]
    stop_service_with()
}

fn stop_service_with<#[cfg(windows)] T>(
    #[cfg(windows)] open: impl FnOnce(u32) -> Result<T>,
    #[cfg(windows)] hosted: impl FnOnce(u32) -> bool,
    #[cfg(windows)] wait_for_exit: impl FnOnce(T) -> bool,
    #[cfg(windows)] module_wait: Duration,
) -> Result<()> {
    let _control = control_lock()?;
    let root = root()?;
    let (running, pid) = status()?;
    if !running {
        return remove_if_present(&root.join("scheduled-tasks-service.stop"));
    }
    #[cfg(windows)]
    let process = match pid.and_then(|value| open(value).ok()) {
        Some(process) => process,
        None if !status()?.0 => {
            return remove_if_present(&root.join("scheduled-tasks-service.stop"))
        }
        None => return Err("无法打开定时任务后台退出等待句柄".into()),
    };
    #[cfg(not(windows))]
    let _ = pid;
    std::fs::write(root.join("scheduled-tasks-service.stop"), b"stop")
        .map_err(|_| "无法发送定时任务后台停止请求")?;
    #[cfg(windows)]
    {
        if pid.is_some_and(hosted) {
            let deadline = Instant::now() + module_wait;
            while status()?.0 {
                if Instant::now() >= deadline {
                    return Err("等待定时任务模块退出超时".into());
                }
                thread::sleep(Duration::from_millis(50));
            }
        } else if !wait_for_exit(process) {
            return Err("等待定时任务后台退出超时".into());
        }
    }
    #[cfg(not(windows))]
    {
        let deadline = Instant::now() + Duration::from_secs(30);
        while status()?.0 {
            if Instant::now() >= deadline {
                return Err("等待定时任务后台退出超时".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    remove_if_present(&root.join("scheduled-tasks-service.stop"))
}

#[cfg(test)]
mod tests;
