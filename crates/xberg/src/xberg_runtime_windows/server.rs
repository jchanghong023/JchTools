use super::background::{background_allowed, identity, maintenance_peer, pipe_name};
use super::client::{log_response, submission_acknowledgement};
use super::deadline::IoDeadline;
use super::engine::{
    activate_runtime, detach_waiter, fail_pending, kill_engine, log_engine_exit,
    poll_engine_stop, stop_owned_engine, wait_engine, Engine, EngineProcess, SCENE_BUSY,
};
use super::message::{read_json, write_json};
use super::{diagnostic_id, Pending, BROKER_PROTOCOL, QUERY_TIMEOUT};
use fs2::FileExt;
use jchtools_foundation::{logging, xberg_settings};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, INVALID_HANDLE_VALUE,
};

struct HostedState {
    ready: AtomicBool,
    stopped: AtomicBool,
    retiring: AtomicBool,
    stopping: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    engine: Arc<Mutex<Option<Engine>>>,
}

static HOST: OnceLock<Arc<HostedState>> = OnceLock::new();

pub(crate) fn hosted_ownership() -> Option<bool> {
    ownership(HOST.get())
}

pub(crate) fn hosted_engine_active() -> Option<bool> {
    engine_activity(HOST.get()?)
}

fn engine_activity(host: &HostedState) -> Option<bool> {
    if !host.ready.load(Ordering::Acquire) || host.stopped.load(Ordering::Acquire) {
        return None;
    }
    let slot = host.engine.try_lock().ok()?;
    active_scene_count(&slot).map(|active| active != 0)
}

fn ownership(host: Option<&Arc<HostedState>>) -> Option<bool> {
    host.map(|host| host.ready.load(Ordering::Acquire))
}

/// 等待同一宿主的引擎回收，不能等待正在调用此函数的宿主进程退出。
pub(crate) fn wait_for_hosted_stop(timeout: Duration) -> Result<(), String> {
    wait_for_stop(HOST.get(), timeout)
}

fn wait_for_stop(host: Option<&Arc<HostedState>>, timeout: Duration) -> Result<(), String> {
    let host = host.ok_or("统一后台没有登记共享引擎")?;
    let deadline = Instant::now() + timeout;
    while !host.stopped.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return Err("共享引擎仍在收尾，请稍后重试".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

pub(crate) fn retire_idle_host_if(reserve: impl FnOnce() -> bool) -> bool {
    retire_idle_with(HOST.get(), jchtools_foundation::app_exit::paused, reserve)
}

fn retire_idle_with(
    host: Option<&Arc<HostedState>>,
    paused: impl FnOnce() -> bool,
    reserve: impl FnOnce() -> bool,
) -> bool {
    let Some(host) = host else { return false };
    let Ok(engine) = host.engine.lock() else {
        return false;
    };
    if host.retiring.load(Ordering::Acquire) {
        return true;
    }
    if !host.ready.load(Ordering::Acquire)
        || host.stopping.load(Ordering::Acquire)
        || paused()
        || host.connections.load(Ordering::Acquire) != 0
        || active_scene_count(&engine) != Some(0)
    {
        return false;
    }
    // 在接单和维护共用的闸门内提交临时退休；常驻入口仍可优先取得宿主。
    if !reserve() {
        return false;
    }
    host.retiring.store(true, Ordering::Release);
    host.stopping.store(true, Ordering::Release);
    true
}

fn active_scene_count<P: EngineProcess>(slot: &Option<Engine<P>>) -> Option<usize> {
    let Some(engine) = slot else { return Some(0) };
    // EOF 或无效响应可以报告失败，但不是进程已经退出的证据。
    let pending = engine.pending.lock().ok()?;
    (!engine.needs_reap())
        .then(|| pending.values().filter(|entry| entry.lane.is_some()).count())
}

/// 引擎终态从 pending 移除后，客户端管道仍可能等待取走响应。
/// 停止看门狗必须等已解析登记的请求处理结束，不能仅凭引擎场景已空就退出代理。
pub(super) struct ActiveHandler(Arc<AtomicUsize>);
impl ActiveHandler {
    pub(super) fn new(active: &Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(active))
    }
}
impl Drop for ActiveHandler {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PipeSecurity(windows_sys::Win32::Security::SECURITY_ATTRIBUTES);

impl PipeSecurity {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SECURITY_ATTRIBUTES,
        };
        let sddl: Vec<_> = "D:P(A;;GA;;;SY)(A;;GA;;;OW)"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let length =
            u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?;
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: 有效宽字符串和可写输出指针；成功后描述符由 PipeSecurity 独占。
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(SECURITY_ATTRIBUTES {
            nLength: length,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        }))
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: 描述符由转换函数分配并由本对象独占。
        unsafe { LocalFree(self.0.lpSecurityDescriptor) };
    }
}

struct PipeInstance<'a> {
    name: &'a [u16],
    security: &'a windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
    access: u32,
    mode: u32,
    instances: u32,
    buffer_bytes: u32,
}

fn open_pipe<P>(
    name: &str,
    create: impl FnOnce(PipeInstance<'_>) -> io::Result<P>,
) -> io::Result<P> {
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let security = PipeSecurity::new()?;
    create(PipeInstance {
        name: &name,
        security: &security.0,
        access: 3, // PIPE_ACCESS_DUPLEX
        mode: 8,   // PIPE_REJECT_REMOTE_CLIENTS
        instances: 64,
        buffer_bytes: 65536,
    })
}

fn create_pipe(name: &str) -> io::Result<File> {
    use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
    open_pipe(name, |instance| {
        // SAFETY: 属性与名字在调用期间存活；拒绝远程客户端，允许多个本地请求并发连接。
        let raw = unsafe {
            CreateNamedPipeW(
                instance.name.as_ptr(),
                instance.access,
                instance.mode,
                instance.instances,
                instance.buffer_bytes,
                instance.buffer_bytes,
                0,
                instance.security,
            )
        };
        // LocalFree 也会调用 Win32；必须在释放描述符之前保存创建失败的原始错误码。
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 将新建管道句柄唯一所有权交给 File。
        Ok(unsafe { File::from_raw_handle(raw.cast()) })
    })
}

pub(super) trait BrokerPipe: Read + Write {
    type Deadline;
    fn deadline(&self) -> Result<Self::Deadline, String>;
    fn flush_delivery(&self) -> io::Result<()>;
    fn maintenance_allowed(&self) -> bool;
    fn client_process(&self) -> Caller;
    fn client_gone(&self, process: &Caller) -> bool;
}

pub(super) enum Caller<P = File> {
    Process(P),
    Gone,
    Unconfirmed,
}

impl<P> Caller<P> {
    fn observe(pid: Option<u32>, open: impl FnOnce(u32) -> io::Result<P>) -> Self {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        match pid.map(open) {
            Some(Ok(process)) => Self::Process(process),
            Some(Err(error))
                if error.raw_os_error().and_then(|code| u32::try_from(code).ok())
                    == Some(ERROR_INVALID_PARAMETER) =>
            {
                Self::Gone
            }
            _ => Self::Unconfirmed,
        }
    }

    fn disconnected(
        &self,
        exited: impl FnOnce(&P) -> bool,
        pipe_status: impl FnOnce() -> io::Result<()>,
    ) -> bool {
        match self {
            Self::Gone => return true,
            Self::Process(process) if exited(process) => return true,
            _ => {}
        }
        pipe_status().is_err_and(|error| {
            matches!(
                error.raw_os_error().and_then(|code| u32::try_from(code).ok()),
                Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
            )
        })
    }
}

impl BrokerPipe for File {
    type Deadline = IoDeadline;

    fn deadline(&self) -> Result<IoDeadline, String> {
        IoDeadline::new(QUERY_TIMEOUT)
    }

    fn flush_delivery(&self) -> io::Result<()> {
        // SAFETY: 有效管道；等待客户端取走响应，调用方负责设置 I/O 期限。
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(self.as_raw_handle().cast())
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn maintenance_allowed(&self) -> bool {
        client_pid(self).and_then(|pid| maintenance_peer(pid, false)).is_some()
    }

    fn client_process(&self) -> Caller {
        Caller::observe(client_pid(self), super::client::observe_process)
    }

    fn client_gone(&self, process: &Caller) -> bool {
        process.disconnected(super::client::process_exited, || {
            // SAFETY: self 持有服务端句柄；仅查询连接状态，不读取缓冲区。
            let connected = unsafe {
                windows_sys::Win32::System::Pipes::PeekNamedPipe(
                    self.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if connected == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }
}

fn client_pid(pipe: &File) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: pipe 是已连接的服务器端点，pid 是可写的 DWORD。
    let known = unsafe {
        windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
            pipe.as_raw_handle(),
            &raw mut pid,
        )
    };
    (known != 0).then_some(pid)
}

/// 命名管道响应须等客户端读走后才关闭；控制确认也不能绕过这一收尾。
pub(super) fn write_pipe_response(
    pipe: &mut impl BrokerPipe,
    response: &Value,
    caller_pid: Option<u64>,
    started: Instant,
) -> Result<(), String> {
    let _guard = pipe.deadline()?;
    write_json(pipe, response)?;
    tracing::debug!(
        event = "xberg_broker_response_sent",
        caller_pid,
        elapsed_ms = logging::elapsed_ms(started),
        "共享代理响应已发送"
    );
    if let Err(error) = pipe.flush_delivery() {
        tracing::warn!(
            event = "xberg_broker_response_flush_failed",
            stage = "response_flush",
            caller_pid,
            code = error.raw_os_error(),
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理响应已写出，但未确认客户端取走；保持原有返回语义"
        );
    }
    Ok(())
}

/// 子函数失败时携带出错阶段：错误文案保持原文，stage 供外层还原
/// xberg_broker_dispatch_failed / xberg_broker_request_failed 的原字段值，
/// 替代原先跨闭包可变捕获的 stage 追踪。
#[derive(Debug)]
pub(super) struct StagedError {
    pub(super) stage: &'static str,
    pub(super) error: String,
}

trait Runtime<P: EngineProcess> {
    fn paused(&self) -> bool;
    fn exit_committed(&self) -> bool;
    fn saved_root(&self) -> Result<PathBuf, String>;
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    fn spawn(&self, root: &Path) -> Result<Engine<P>, String>;
    fn activate(
        &self,
        slot: &mut Option<Engine<P>>,
        root: &Path,
        preserve_media: bool,
    ) -> Result<Value, String>;
}

struct WindowsRuntime;

impl Runtime<std::process::Child> for WindowsRuntime {
    fn paused(&self) -> bool {
        HOST.get().is_some() && jchtools_foundation::app_exit::paused()
    }

    fn exit_committed(&self) -> bool {
        HOST.get().is_some() && jchtools_foundation::app_exit::stopping()
    }

    fn saved_root(&self) -> Result<PathBuf, String> {
        xberg_settings::required()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn spawn(&self, root: &Path) -> Result<Engine, String> {
        Engine::spawn(root)
    }

    fn activate(
        &self,
        slot: &mut Option<Engine>,
        root: &Path,
        preserve_media: bool,
    ) -> Result<Value, String> {
        activate_runtime(slot, root, preserve_media)
    }
}

/// 后台状态及停止命令：状态快照与停止变更在
/// 引擎锁内完成，控制响应在本函数内写回。返回 None 表示非控制命令，交回
/// 推理分发；拒绝强制停止的写回失败仍记 dispatch 阶段，正常写回失败记
/// response_write，与原内联分支一致。
pub(super) fn handle_control_request<P: EngineProcess>(
    engine: &Mutex<Option<Engine<P>>>,
    stopping: &AtomicBool,
    request: &Value,
    pipe: &mut impl BrokerPipe,
    command: &'static str,
    context: (Option<u64>, Instant),
    active_handlers: &AtomicUsize,
) -> Option<Result<(), StagedError>> {
    let (caller_pid, started) = context;
    let requested = request["command"].as_str()?;
    let maintenance = matches!(requested, "broker-update-state" | "broker-update-stop");
    if !maintenance
        && !matches!(
            requested,
            "broker-state" | "broker-stop" | "broker-force-stop"
        )
    {
        return None;
    }
    Some((|| {
        if maintenance && !pipe.maintenance_allowed() {
            let response = json!({"id":request["id"],"ok":false,"error":"只接受本安装的共享后台维护请求","jchtools_broker_protocol":BROKER_PROTOCOL});
            return write_pipe_response(pipe, &response, caller_pid, started).map_err(|error| {
                StagedError {
                    stage: "response_write",
                    error,
                }
            });
        }
        // 状态快照与停止变更在锁内完成；交付由 Flush 和 ActiveHandler 保证。
        let mut slot = engine.lock().map_err(|_| StagedError {
            stage: "dispatch",
            error: "后台状态异常".into(),
        })?;
        if request["command"] == "broker-stop" {
            stopping.store(true, Ordering::Release);
        }
        if request["command"] == "broker-force-stop" {
            let task_active = slot.as_ref().is_some_and(|e| {
                e.pending.lock().map_or(true, |p| {
                    e.needs_reap() || p.values().any(|v| match v.lane {
                        Some("snapshot") => !v.cancel_requested,
                        Some(_) => true,
                        None => false,
                    })
                })
            });
            if task_active {
                tracing::warn!(
                    event = "xberg_broker_control_failed",
                    stage = "active_tasks",
                    command,
                    "共享代理拒绝强制停止：仍有其他场景任务"
                );
                let response = json!({"id":request["id"],"ok":false,"error":"文档、媒体或未取消的截图任务尚未结束，不能强制退出","jchtools_broker_protocol":BROKER_PROTOCOL});
                drop(slot);
                return write_pipe_response(pipe, &response, caller_pid, started).map_err(
                    |error| StagedError {
                        stage: "dispatch",
                        error,
                    },
                );
            }
            stopping.store(true, Ordering::Release);
            stop_owned_engine(&mut slot, "force_stop").map_err(|error| StagedError {
                stage: "dispatch",
                error,
            })?;
        }
        let active = active_scene_count(&slot);
        if maintenance {
            if stopping.load(Ordering::Acquire)
                || active != Some(0)
                || active_handlers.load(Ordering::Acquire) > 1
            {
                drop(slot);
                let response = json!({"id":request["id"],"ok":false,"error":"共享后台仍有任务或正在退出，请稍后重试安装","jchtools_broker_protocol":BROKER_PROTOCOL});
                return write_pipe_response(pipe, &response, caller_pid, started).map_err(
                    |error| StagedError {
                        stage: "response_write",
                        error,
                    },
                );
            }
            if requested == "broker-update-stop" {
                stopping.store(true, Ordering::Release);
            }
        }
        let original_pending = request["target_id"].as_str().map(|target_id| {
            slot.as_mut().is_some_and(|current| {
                if current.needs_reap() {
                    // 通信断裂会清空等待端，但只在确认原进程退出后答复已结束。
                    return current.child.try_wait().map_or(true, |status| status.is_none());
                }
                current.pending.lock().map_or(true, |pending| pending.contains_key(target_id))
            })
        });
        let response = json!({"id":request["id"],"ok":true,"running":true,"active":active,"original_pending":original_pending,"stopping":stopping.load(Ordering::Acquire),"jchtools_broker_protocol":BROKER_PROTOCOL});
        drop(slot); // 控制客户端未读响应不能阻塞其他请求或停止回收。
        log_response("broker", command, &response, started, None);
        write_pipe_response(pipe, &response, caller_pid, started).map_err(|error| StagedError {
            stage: "response_write",
            error,
        })
    })())
}

/// 引擎获取：退出探测、broken 引擎重建（T-23）、目录切换校验与按需 spawn，
/// 全部在调用方持有的引擎槽锁内完成。返回 Ok(Some(response)) 表示取消目标
/// 已不在场、直接按空应答短路；Ok(None) 表示引擎已就绪，继续推理分发。
fn acquire_engine_for_request<P: EngineProcess>(
    slot: &mut Option<Engine<P>>,
    root: &Path,
    request: &Value,
    runtime: &impl Runtime<P>,
) -> Result<Option<Value>, StagedError> {
    let mut stage = "engine_exit_probe";
    // 通信失败可以先向客户端报错，但只有确认退出才允许替换原代次。
    if let Some(dead) = slot.as_ref().filter(|engine| engine.needs_reap()) {
        tracing::warn!(
            event = "xberg_engine_rebuild_started",
            reason = "communication_broken",
            old_pid = dead.child.id(),
            "共享引擎通信断裂：终结旧引擎并重建（T-23）"
        );
        poll_engine_stop(slot, "broken_rebuild").map_err(|error| StagedError {
            stage: "engine_reap",
            error: format!("旧共享引擎退出未确认，请稍后重试：{error}"),
        })?;
    } else if let Some(current) = slot.as_mut() {
        if let Some(status) = current.child.try_wait().map_err(|e| StagedError {
            stage,
            error: e.to_string(),
        })? {
            log_engine_exit(current, status, "observed_exit");
            fail_pending(&current.pending, &current.broken);
            slot.take();
        }
    }
    if let Some(current) = slot.as_mut() {
        if current.root != root {
            stage = "runtime_switch_validate";
            let required = runtime
                .saved_root()
                .map_err(|error| StagedError { stage, error })?;
            let saved = runtime.canonicalize(&required).map_err(|e| StagedError {
                stage,
                error: e.to_string(),
            })?;
            if saved != root {
                return Err(StagedError {
                    stage,
                    error: "请求使用旧目录，请读取最新共享配置".into(),
                });
            }
            if current
                .pending
                .lock()
                .map_err(|_| StagedError {
                    stage,
                    error: "共享请求表异常".into(),
                })?
                .values()
                .any(|p| p.lane.is_some())
            {
                return Err(StagedError {
                    stage,
                    error: "新来源已保存，等待当前任务安全结束后切换".into(),
                });
            }
            kill_engine(current, "runtime_switch").map_err(|e| StagedError {
                stage,
                error: e.to_string(),
            })?;
            wait_engine(current, "runtime_switch").map_err(|e| StagedError {
                stage,
                error: e.to_string(),
            })?;
            fail_pending(&current.pending, &current.broken);
            slot.take();
        }
    }
    if slot.is_none() {
        // 取消的目标只存在于引擎内的在途任务；引擎不在场（进程退出、通信
        // 断裂终结后的空档或停止窗口）时目标必然已按失败终态交付，为一条
        // 取消重新拉起引擎只会白付进程启动与模型加载，停止窗口内还会被
        // 看门狗立刻终结。按「无事可取消」直接应答，不进入 spawn 分支。
        if request["command"] == "cancel" {
            tracing::info!(
                event = "xberg_cancel_without_engine",
                accepted = false,
                "取消目标的引擎已不在场，不重新启动引擎"
            );
            return Ok(Some(json!({"id":request["id"],"ok":true,"accepted":false})));
        }
        stage = "saved_runtime_validate";
        let required = runtime
            .saved_root()
            .map_err(|error| StagedError { stage, error })?;
        let saved = runtime.canonicalize(&required).map_err(|e| StagedError {
            stage,
            error: format!("已保存的 Xberg 目录不可读：{e}"),
        })?;
        if saved != root {
            return Err(StagedError {
                stage,
                error: "请求目录与 SQLite 保存的共享 Xberg 目录不一致".into(),
            });
        }
        stage = "engine_spawn";
        *slot = Some(
            runtime
                .spawn(&saved)
                .map_err(|error| StagedError { stage, error })?,
        );
    }
    Ok(None)
}

/// 推理请求调度：停止闸门与随包激活在引擎锁内完成，随后经引擎获取（退出
/// 探测、broken 重建、目录切换、按需 spawn）进入提交、可选登记 ACK 与终态
/// 等待；等待响应前显式释放引擎锁。失败携带出错阶段供外层日志还原。
pub(super) fn dispatch_inference(
    engine: &Mutex<Option<Engine>>,
    stopping: &AtomicBool,
    pipe: &mut impl BrokerPipe,
    envelope: &Value,
    request: Value,
    root: &Path,
    started: Instant,
) -> Result<Value, StagedError> {
    dispatch(
        engine,
        stopping,
        pipe,
        envelope,
        request,
        root,
        started,
        &WindowsRuntime,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch<P: EngineProcess>(
    engine: &Mutex<Option<Engine<P>>>,
    stopping: &AtomicBool,
    pipe: &mut impl BrokerPipe,
    envelope: &Value,
    request: Value,
    root: &Path,
    started: Instant,
    runtime: &impl Runtime<P>,
) -> Result<Value, StagedError> {
    let snapshot = request["command"] == "ocr_snapshot";
    let cli = envelope["cancel_on_disconnect"] == true && snapshot;
    let document = matches!(request["command"].as_str(), Some("extract" | "transcribe"));
    let caller = if cli || document {
        let caller = pipe.client_process();
        if pipe.client_gone(&caller) {
            return Err(client_gone());
        }
        Some(caller)
    } else {
        None
    };
    let mut stage = "engine_lock";
    let mut slot = engine.lock().map_err(|_| StagedError {
        stage,
        error: "共享引擎状态异常".into(),
    })?;
    stage = "stopping_gate";
    // 预检只拦独立入口和配置切换；已受理的截图、批次和收发仍会提交后续请求。
    let new_work = cli || request["command"] == "broker-activate-bundled";
    if request["command"] != "cancel"
        && (stopping.load(Ordering::Acquire)
            || runtime.exit_committed()
            || (new_work && runtime.paused()))
    {
        return Err(StagedError {
            stage,
            error: "后台正在退出，不接受新请求".into(),
        });
    }
    if request["command"] == "broker-activate-bundled" {
        stage = "bundled_activation";
        let root = runtime.canonicalize(root).map_err(|error| StagedError {
            stage,
            error: format!("随包 Xberg 目录不可读：{error}"),
        })?;
        return runtime
            .activate(
                &mut slot,
                &root,
                request["preserve_media"].as_bool().unwrap_or(false),
            )
            .map(|mut response| {
                response["id"] = request["id"].clone();
                response
            })
            .map_err(|error| StagedError { stage, error });
    }
    if let Some(response) = acquire_engine_for_request(&mut slot, root, &request, runtime)? {
        return Ok(response);
    }
    let current = slot.as_ref().ok_or_else(|| StagedError {
        stage,
        error: "共享引擎初始化失败".into(),
    })?;
    if current.root != root {
        return Err(StagedError {
            stage,
            error: "Xberg 新目录已保存；常驻引擎仍使用原目录。请从托盘退出后台并重新打开秒启工具箱后使用新目录，不会中断当前任务或启动第二个引擎".into(),
        });
    }
    if request["command"] == "keepalive" {
        return Ok(json!({"id":request["id"],"ok":true,"jchtools_xberg_pid":current.child.id()}));
    }
    stage = "engine_submit";
    if caller.as_ref().is_some_and(|caller| pipe.client_gone(caller)) {
        return Err(client_gone());
    }
    let timeout =
        Duration::from_millis(request["timeout_ms"].as_u64().unwrap_or(15_000)) + QUERY_TIMEOUT;
    let pid = current.child.id();
    let acknowledgement = (envelope["acknowledge_submission"] == true)
        .then(|| submission_acknowledgement(&request, pid));
    let (receive, wire_id, external_id) = if cli {
        // 即使同一引擎的两条连接复用了外部 ID，也不会继承前一连接的引擎请求。
        let wire_id = logging::new_operation_id();
        tracing::debug!(
            event = "xberg_cli_request_owned",
            request_id = diagnostic_id(request["id"].as_str()),
            engine_request_id = %wire_id,
            engine_pid = current.child.id(),
            "独立 OCR 请求绑定原连接和引擎"
        );
        let mut wire = request;
        let id = std::mem::replace(&mut wire["id"], json!(wire_id));
        (current.submit_cli(wire), wire_id, Some(id))
    } else {
        let wire_id = request["id"].as_str().unwrap_or_default().to_owned();
        (current.submit(request), wire_id, None)
    };
    let receive = receive.map_err(|error| StagedError {
        stage: if error == SCENE_BUSY { "scene_busy" } else { stage },
        error,
    })?;
    let pending = Arc::clone(&current.pending);
    drop(slot); // 等待响应时不持有引擎锁；截图、取消和查询可立即提交。
    let ack = acknowledgement.map_or(Ok(()), |frame| acknowledge(pipe, &frame, pid));
    if caller.is_some() || (snapshot && ack.is_err()) {
        if ack.is_err() {
            tracing::warn!(engine_pid = pid, stage = "submission_acknowledgement", "受理回执未交付，继续追踪原请求");
        }
        let lane = if cli {
            "cli"
        } else if snapshot {
            "snapshot"
        } else {
            "document"
        };
        let mut response = wait_owned_terminal(
            &receive,
            || caller.as_ref().is_some_and(|caller| pipe.client_gone(caller)),
            || cancel_original(engine, &pending, &wire_id, lane),
            ack.is_err(),
            timeout,
            cli,
        )?;
        if let Some(id) = external_id {
            response["id"] = id;
        }
        response["jchtools_xberg_pid"] = json!(pid);
        response["jchtools_broker_pid"] = json!(std::process::id());
        return Ok(response);
    }
    ack?;
    wait_for_terminal(
        &pending,
        &wire_id,
        receive,
        snapshot,
        timeout,
        pid,
        started,
    )
}

fn acknowledge(pipe: &mut impl BrokerPipe, frame: &Value, pid: u32) -> Result<(), StagedError> {
    let stage = "submission_acknowledgement";
    let _guard = pipe.deadline().map_err(|error| StagedError { stage, error })?;
    write_json(pipe, frame)
        .map_err(|error| StagedError { stage, error })?;
    tracing::debug!(
        event = "xberg_broker_submission_acknowledged",
        engine_pid = pid,
        "原请求已登记排队，向原连接交付确认"
    );
    Ok(())
}

const CLIENT_POLL: Duration = Duration::from_millis(20);

fn client_gone() -> StagedError {
    StagedError {
        stage: "client_gone",
        error: "推理客户端已离开；未转交原请求结果".into(),
    }
}

fn cancel_original<P: EngineProcess>(
    engine: &Mutex<Option<Engine<P>>>,
    generation: &Pending,
    wire_id: &str,
    lane: &str,
) -> bool {
    let Ok(slot) = engine.lock() else { return false };
    let Some(current) = slot
        .as_ref()
        .filter(|current| Arc::ptr_eq(&current.pending, generation))
    else {
        return true; // 更换代次前必须确认原进程已经退出。
    };
    current.cancel_abandoned(wire_id, lane)
}

fn wait_owned_terminal(
    receive: &mpsc::Receiver<Value>,
    mut gone: impl FnMut() -> bool,
    mut cancel_original: impl FnMut() -> bool,
    mut abandon: bool,
    timeout: Duration,
    discard_on_timeout: bool,
) -> Result<Value, StagedError> {
    let started = Instant::now();
    let mut cancelling = false;
    loop {
        match receive.recv_timeout(CLIENT_POLL) {
            Ok(response) if !abandon && !gone() => return Ok(response),
            Ok(_) => return Err(client_gone()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(if abandon {
                    client_gone()
                } else {
                    StagedError {
                        stage: "engine_terminal_wait",
                        error: "共享 Xberg 未返回请求终态；未终止其他任务".into(),
                    }
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let timed_out = started.elapsed() >= timeout;
        abandon |= gone() || (discard_on_timeout && timed_out);
        if (abandon || timed_out) && !cancelling {
            cancelling = cancel_original();
        }
        if abandon && cancelling {
            // 取消 ACK 不代表模型已停；留在原登记直到终态或引擎通信断裂。
            let _ = receive.recv();
            return Err(client_gone());
        }
    }
}

fn wait_for_terminal(
    pending: &Pending,
    id: &str,
    receive: mpsc::Receiver<Value>,
    snapshot: bool,
    timeout: Duration,
    pid: u32,
    started: Instant,
) -> Result<Value, StagedError> {
    let stage = "engine_terminal_wait";
    let terminal = if snapshot {
        // 模型 Ready 和取消 ACK 均不能释放截图 lane；持续等待原请求真实终态。
        receive
            .recv()
            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
    } else {
        receive.recv_timeout(timeout)
    };
    let result = terminal.map_err(|error| {
        let timed_out = matches!(error, mpsc::RecvTimeoutError::Timeout);
        if timed_out {
            detach_waiter(pending, id, pid);
        }
        tracing::warn!(
            event = "xberg_broker_terminal_wait_failed",
            engine_pid = pid,
            stage = "engine_terminal_wait",
            timed_out,
            request_id = diagnostic_id(Some(id)),
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理未收到请求终态"
        );
        StagedError {
            stage,
            error: if timed_out {
                "共享 Xberg 未返回请求终态；任务尚未确认结束，迟到结果不会交给新请求".into()
            } else {
                "共享 Xberg 未返回请求终态；未终止其他任务".to_string()
            },
        }
    });
    result.map(|mut response| {
        response["jchtools_xberg_pid"] = json!(pid);
        response["jchtools_broker_pid"] = json!(std::process::id());
        response
    })
}

pub(super) fn handle(
    pipe: impl BrokerPipe,
    engine: &Mutex<Option<Engine>>,
    stopping: &AtomicBool,
    active_handlers: &Arc<AtomicUsize>,
) -> Result<(), String> {
    handle_connection(pipe, engine, stopping, active_handlers, dispatch_inference)
}

fn handle_connection<P: EngineProcess, T: BrokerPipe>(
    pipe: T,
    engine: &Mutex<Option<Engine<P>>>,
    stopping: &AtomicBool,
    active_handlers: &Arc<AtomicUsize>,
    dispatch: impl FnOnce(
        &Mutex<Option<Engine<P>>>,
        &AtomicBool,
        &mut T,
        &Value,
        Value,
        &Path,
        Instant,
    ) -> Result<Value, StagedError>,
) -> Result<(), String> {
    let started = Instant::now();
    let mut reader = BufReader::new(pipe);
    let mut envelope = {
        let _guard = reader.get_ref().deadline()?;
        read_json(&mut reader)?
    };
    // 完整 JSON 及读取期限看门狗结束后才登记，未提交请求的连接不能拖住退出。
    // 与停止变更、停止看门狗共用状态锁，确保退出检查不会越过已登记响应的交付。
    let _handler = {
        let _slot = engine.lock().map_err(|_| "后台状态异常")?;
        if stopping.load(Ordering::Acquire) {
            None
        } else {
            Some(ActiveHandler::new(active_handlers))
        }
    };
    // 只保留回包和诊断需要的标识，图片正文随请求移入引擎队列。
    let request = envelope
        .get_mut("request")
        .map(Value::take)
        .unwrap_or_default();
    let response_id = request["id"].clone();
    let fallback_id;
    let operation_id = if let Some(id) =
        diagnostic_id(envelope["diagnostic"]["operation_id"].as_str())
            .or_else(|| diagnostic_id(request["id"].as_str()))
    {
        id
    } else {
        fallback_id = logging::new_operation_id();
        &fallback_id
    };
    let span = logging::operation_span_with_id("xberg_runtime", "broker_handle", operation_id);
    let request_id = diagnostic_id(response_id.as_str());
    let _entered = span.enter();
    let command = super::diagnostic_command(request["command"].as_str());
    let parent_operation_id = diagnostic_id(envelope["diagnostic"]["parent_operation_id"].as_str());
    let caller_pid = envelope["diagnostic"]["caller_pid"].as_u64();
    if command == "keepalive" {
        tracing::debug!(
            event = "xberg_broker_request_started",
            request_id,
            attempt = 1,
            parent_operation_id,
            caller_pid,
            command,
            timeout_ms = request["timeout_ms"].as_u64(),
            "共享代理接收到客户端请求"
        );
    } else {
        tracing::info!(
            event = "xberg_broker_request_started",
            request_id,
            attempt = 1,
            parent_operation_id,
            caller_pid,
            command,
            timeout_ms = request["timeout_ms"].as_u64(),
            target_request_id = diagnostic_id(request["target_id"].as_str()),
            "共享代理接收到客户端请求"
        );
    }
    let mut stage = "dispatch";
    let result = (|| {
        if request["command"] == "broker-lease" {
            let pipe = reader.get_mut();
            let client = pipe.client_process();
            let leased = {
                let _slot = engine.lock().map_err(|_| "后台状态异常")?;
                !stopping.load(Ordering::Acquire)
                    && !WindowsRuntime.paused()
                    && !pipe.client_gone(&client)
            };
            let response = json!({
                "id": request["id"], "ok": leased,
                "error": if leased { None } else { Some("共享后台正在收尾，尚未提交识别") },
                "jchtools_broker_protocol": BROKER_PROTOCOL,
            });
            write_pipe_response(pipe, &response, caller_pid, started)?;
            if leased {
                while !pipe.client_gone(&client) {
                    std::thread::sleep(CLIENT_POLL);
                }
            }
            return Ok(());
        }
        if let Some(outcome) = handle_control_request(
            engine,
            stopping,
            &request,
            reader.get_mut(),
            command,
            (caller_pid, started),
            active_handlers,
        ) {
            return outcome.map_err(|staged| {
                stage = staged.stage;
                staged.error
            });
        }
        stage = "runtime_dir";
        let root = PathBuf::from(envelope["runtime_dir"].as_str().ok_or("缺少 Xberg 目录")?);
        let response = dispatch(
            engine,
            stopping,
            reader.get_mut(),
            &envelope,
            request,
            &root,
            started,
        );
        if response.as_ref().is_err_and(|error| error.stage == "client_gone") {
            stage = "client_gone";
            return response.map(|_| ()).map_err(|error| error.error);
        }
        let mut response = response.unwrap_or_else(|staged: StagedError| {
            stage = staged.stage;
            tracing::warn!(
                event = "xberg_broker_dispatch_failed",
                command,
                stage,
                elapsed_ms = logging::elapsed_ms(started),
                "共享代理请求调度失败"
            );
            let kind = if stage == "scene_busy" { "scene_busy" } else { "shared_runtime" };
            json!({"id":response_id,"ok":false,"error_kind":kind,"error":staged.error})
        });
        response["jchtools_broker_protocol"] = json!(BROKER_PROTOCOL);
        response["jchtools_broker_pid"] = json!(std::process::id());
        log_response("broker", command, &response, started, None);
        stage = "response_write";
        write_pipe_response(reader.get_mut(), &response, caller_pid, started)
    })();
    match &result {
        Ok(()) if command == "keepalive" => tracing::debug!(
            event = "xberg_broker_request_completed",
            request_id,
            parent_operation_id,
            attempt = 1,
            caller_pid,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理已完成保活响应发送"
        ),
        Ok(()) => tracing::info!(
            event = "xberg_broker_request_completed",
            request_id,
            parent_operation_id,
            attempt = 1,
            caller_pid,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理已完成请求响应发送"
        ),
        Err(_) => tracing::warn!(
            event = "xberg_broker_request_failed",
            request_id,
            parent_operation_id,
            attempt = 1,
            caller_pid,
            command,
            stage,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理请求处理失败"
        ),
    }
    result
}

/// 代理是内部常驻进程，只经命名管道通信，不使用任何继承来的标准句柄。
/// Windows 上 Rust std 即使把本进程 stdio 全部置为 null，CreateProcess 仍会沿
/// 可继承句柄链把祖父进程（cargo / PowerShell 的 `& cmd 2>&1` 捕获）的匿名管道
/// 写端带进本进程；代理常驻会让上层捕获永远等不到 EOF，测试与验收管线悬挂
/// （回归：tests/xberg_shared_process.rs broker_does_not_hold_client_capture_pipes）。
/// 此处仅在 serve() 最前执行：本进程尚未创建任何自有管道，std 句柄是 NUL
/// 字符设备，能命中的只有继承来的管道。
pub(crate) fn close_inherited_pipes() {
    use windows_sys::Win32::Foundation::HANDLE;
    close_pipes((4usize..65536).step_by(4), live_file_type, |value| {
        // SAFETY: 仅关闭本进程内确认为继承管道的句柄，此后不再有任何引用。
        let closed = unsafe { CloseHandle(value as HANDLE) };
        debug_assert_ne!(closed, 0);
    });
}

fn live_file_type(value: usize) -> Option<u32> {
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::GetFileType;
    let handle = value as HANDLE;
    let mut flags = 0;
    // SAFETY: 探测本进程句柄；无效值由返回 0 过滤，flags 是有效输出指针。
    let known = unsafe { GetHandleInformation(handle, &raw mut flags) };
    // SAFETY: 仅对有效句柄查询其类型。
    (known != 0).then(|| unsafe { GetFileType(handle) })
}

fn close_pipes(
    handles: impl Iterator<Item = usize>,
    mut live_file_type: impl FnMut(usize) -> Option<u32>,
    close: impl FnMut(usize),
) {
    use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_PIPE;
    handles
        .filter(|&value| live_file_type(value) == Some(FILE_TYPE_PIPE))
        .for_each(close);
}

/// 停止看门狗线程：非停止期巡检断开的引擎；停止后等待任务和写回完成，
/// 通知宿主引擎已回收。不由推理线程决定整个应用何时结束。
pub(super) fn spawn_broker_watchdog(
    engine: Arc<Mutex<Option<Engine>>>,
    stopping: Arc<AtomicBool>,
    active_handlers: Arc<AtomicUsize>,
    started: Instant,
    hosted: bool,
    stopped: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let watch_span = tracing::Span::current();
    std::thread::spawn(move || {
        let _entered = watch_span.enter();
        let mut watchdog = Watchdog::default();
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if watchdog.poll(
                &engine,
                stopping.load(Ordering::Acquire),
                &active_handlers,
                started,
                || hosted,
            ) {
                stopped();
                return;
            }
        }
    })
}

#[derive(Default)]
struct Watchdog {
    engine_lock_failure_logged: bool,
    pending_lock_failure_logged: bool,
}

impl Watchdog {
    fn poll<P: EngineProcess>(
        &mut self,
        engine: &Mutex<Option<Engine<P>>>,
        stopping: bool,
        active_handlers: &AtomicUsize,
        started: Instant,
        hosted: impl FnOnce() -> bool,
    ) -> bool {
        let Ok(mut slot) = engine.lock() else {
            if !self.engine_lock_failure_logged {
                self.engine_lock_failure_logged = true;
                let message = if stopping {
                    "停止看门狗状态锁异常，保持后台运行"
                } else {
                    "共享引擎看门狗状态锁异常，保留既有隔离状态"
                };
                tracing::warn!(
                    event = "xberg_engine_watchdog_failed",
                    stage = "engine_lock",
                    error_kind = "mutex_poisoned",
                    "{message}"
                );
            }
            return false;
        };
        if !stopping {
            // 即使没有下一个请求，也回收因通信断裂而残留的引擎；槽锁保护替换。
            if let Some(dead) = slot.as_ref().filter(|engine| engine.needs_reap()) {
                let engine_pid = dead.child.id();
                if let Err(error) = poll_engine_stop(&mut slot, "broken_watchdog") {
                    tracing::warn!(engine_pid, %error, "通信断裂的引擎仍未确认退出，保留原引擎槽");
                } else {
                    tracing::info!(
                        event = "xberg_engine_watchdog_terminated",
                        engine_pid,
                        "看门狗已完成通信断裂引擎的终结处理（T-23）"
                    );
                }
            }
            return false;
        }
        let active = slot.as_ref().is_some_and(|e| {
            e.pending.lock().map_or_else(
                |_| {
                    if !self.pending_lock_failure_logged {
                        self.pending_lock_failure_logged = true;
                        tracing::warn!(
                            event = "xberg_engine_watchdog_failed",
                            stage = "pending_lock",
                            error_kind = "mutex_poisoned",
                            "停止看门狗不能确认在途场景任务，保持后台运行"
                        );
                    }
                    true
                },
                |p| p.values().any(|v| v.lane.is_some()),
            )
        });
        // 终态可能已从 pending 移除，但处理线程仍在刷出响应。
        if active || active_handlers.load(Ordering::Acquire) != 0 {
            return false;
        }
        if let Some(engine_pid) = slot.as_ref().map(|current| current.child.id()) {
            if let Err(error) = poll_engine_stop(&mut slot, "stop_watchdog") {
                tracing::warn!(engine_pid, %error, "未确认引擎退出，保留句柄等待回收");
                return false;
            }
            tracing::info!(
                event = "xberg_engine_stop_watchdog_terminated",
                engine_pid,
                "停止看门狗已完成共享引擎终结处理（XB-23）"
            );
        }
        if hosted() {
            tracing::info!(
                event = "xberg_broker_stopped",
                elapsed_ms = logging::elapsed_ms(started),
                "共享引擎已回收，报告宿主"
            );
        } else {
            tracing::info!(
                event = "xberg_broker_stopped",
                exit_code = 0,
                elapsed_ms = logging::elapsed_ms(started),
                "共享代理已结束，准备退出"
            );
        }
        true
    }
}

/// 监听循环：创建共享管道实例、等待客户端连接，并为每个连接派生独立处理
/// 线程；ERROR_PIPE_BUSY 时等待局部容量释放后重试，不回收在途共享引擎。
fn accept_loop(
    broker: &impl BrokerEnvironment,
    name: &str,
    engine: &Arc<Mutex<Option<Engine>>>,
    stopping: &Arc<AtomicBool>,
    active_handlers: &Arc<AtomicUsize>,
    ready: Option<HostStartup>,
    host: Option<&HostedState>,
) -> Result<(), String> {
    listen(
        || broker.create(name),
        |pipe| broker.connect(pipe),
        |pipe| {
            let engine = Arc::clone(engine);
            let stopping = Arc::clone(stopping);
            // XB-08/XB-23：停止后仍解析新连接，让已登记任务的取消可达。
            let active_handlers = Arc::clone(active_handlers);
            let connection = host.map(register_connection);
            let span = tracing::Span::current();
            std::thread::spawn(move || {
                let _connection = connection;
                let _entered = span.enter();
                report_connection(handle(pipe, &engine, &stopping, &active_handlers));
            });
        },
        ready,
        || {
            std::thread::sleep(Duration::from_millis(20));
            !host.is_some_and(|host| {
                host.stopping.load(Ordering::Acquire) && !host.ready.load(Ordering::Acquire)
            })
        },
    )
}

fn register_connection(host: &HostedState) -> ActiveHandler {
    // 连接接纳与退休判定使用同一把锁。
    let _gate = host
        .engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ActiveHandler::new(&host.connections)
}

fn report_connection(result: Result<(), String>) {
    if result.is_err() {
        tracing::warn!(
            event = "xberg_broker_connection_failed",
            stage = "receive_or_handle",
            "共享代理连接处理失败"
        );
    }
}

fn connect_pipe_instance(pipe: &File) -> io::Result<()> {
    // SAFETY: 同步管道的有效句柄。
    let connected = unsafe {
        windows_sys::Win32::System::Pipes::ConnectNamedPipe(
            pipe.as_raw_handle().cast(),
            std::ptr::null_mut(),
        )
    };
    if connected == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// 首个管道可用并不代表宿主已经接管。必须等启动方登记就绪后才能接受请求。
struct HostStartup {
    opened: mpsc::SyncSender<()>,
    registered: mpsc::Receiver<()>,
}

impl HostStartup {
    fn publish(self) -> Result<(), String> {
        if self.opened.send(()).is_err() || self.registered.recv().is_err() {
            return Err("共享引擎启动已撤销，不接收请求".into());
        }
        Ok(())
    }
}

fn listen<P>(
    mut create: impl FnMut() -> io::Result<P>,
    mut connect: impl FnMut(&P) -> io::Result<()>,
    mut accept: impl FnMut(P),
    mut ready: Option<HostStartup>,
    mut wait_for_capacity: impl FnMut() -> bool,
) -> Result<(), String> {
    loop {
        let pipe = match create() {
            Ok(pipe) => pipe,
            Err(error) if error.raw_os_error() == Some(231) => {
                // ERROR_PIPE_BUSY：64 个实例仍被客户端持有，只等待局部容量释放。
                // 停止看门狗仍独立推进；不得因接入压力回收在途共享引擎。
                if !wait_for_capacity() {
                    return Err("共享引擎启动已撤销，停止等待管道容量".into());
                }
                continue;
            }
            Err(error) => {
                tracing::error!(
                    event = "xberg_pipe_create_failed",
                    stage = "create_pipe",
                    error_code = error.raw_os_error(),
                    "创建共享管道失败"
                );
                return Err(format!("创建共享管道失败：{error}"));
            }
        };
        if let Some(ready) = ready.take() {
            ready.publish()?;
        }
        if let Err(error) = connect(&pipe) {
            // 客户端已先连接也有效；真正的接受失败须保留 Windows 错误码。
            let code = error.raw_os_error();
            if code != Some(ERROR_PIPE_CONNECTED as i32) {
                tracing::warn!(
                    event = "xberg_pipe_accept_failed",
                    stage = "accept",
                    code,
                    "共享管道接受客户端连接失败"
                );
                continue;
            }
        }
        accept(pipe);
    }
}

pub(crate) fn serve() -> Result<(), String> {
    serve_standalone(
        close_inherited_pipes,
        || jchtools_foundation::app_exit::register(true),
        &WindowsBroker,
        exit_process,
    )
}

fn serve_standalone(
    close_pipes: impl FnOnce(),
    register: impl FnOnce() -> Result<bool, String>,
    broker: &impl BrokerEnvironment,
    exit: impl FnOnce(i32) + Send + 'static,
) -> Result<(), String> {
    close_pipes();
    if !register()? {
        return Ok(());
    }
    // 独立代理兼容入口：只有此独立进程可以在引擎完成后结束整个进程。
    serve_broker(broker, None, BrokerOwner::Standalone(exit))
}

pub(crate) fn start_in_host() -> Result<(), String> {
    launch_host(&HOST, Duration::from_secs(5), WindowsBroker)
}

fn launch_host(
    registered: &OnceLock<Arc<HostedState>>,
    timeout: Duration,
    broker: impl BrokerEnvironment + Send + 'static,
) -> Result<(), String> {
    start_host(registered, timeout, |listener, ready| {
        let span = tracing::Span::current();
        std::thread::Builder::new()
            .name("xberg-host".into())
            .spawn(move || {
                let _entered = span.enter();
                report_host(serve_broker(
                    &broker,
                    Some(ready),
                    BrokerOwner::<fn(i32)>::Hosted(listener),
                ));
            })
            .map(|_| ())
    })
}

fn report_host(result: Result<(), String>) {
    if let Err(error) = result {
        tracing::error!(%error, "统一后台的共享引擎管道已停止");
    }
}

fn start_host(
    registered: &OnceLock<Arc<HostedState>>,
    timeout: Duration,
    launch: impl FnOnce(Arc<HostedState>, HostStartup) -> io::Result<()>,
) -> Result<(), String> {
    let host = Arc::new(HostedState {
        ready: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        retiring: AtomicBool::new(false),
        stopping: Arc::new(AtomicBool::new(false)),
        connections: Arc::new(AtomicUsize::new(0)),
        engine: Arc::new(Mutex::new(None)),
    });
    registered
        .set(Arc::clone(&host))
        .map_err(|_| "共享引擎已登记到统一后台")?;
    let (opened, waiting) = mpsc::sync_channel(1);
    let (confirm, registered) = mpsc::channel();
    launch(Arc::clone(&host), HostStartup { opened, registered })
        .map_err(|error| format!("无法启动共享引擎控制线程：{error}"))?;
    if let Err(error) = waiting.recv_timeout(timeout) {
        host.stopping.store(true, Ordering::Release);
        tracing::warn!(
            event = "xberg_host_start_aborted",
            stage = "first_pipe",
            %error,
            "共享引擎未就绪，已撤销接管并通知看门狗收尾"
        );
        return Err("共享引擎控制线程未就绪；请检查是否已有其他安装在当前会话运行".into());
    }
    host.ready.store(true, Ordering::Release);
    if confirm.send(()).is_err() {
        host.ready.store(false, Ordering::Release);
        host.stopping.store(true, Ordering::Release);
        return Err("共享引擎控制线程在接管前已停止".into());
    }
    Ok(())
}

trait BrokerEnvironment {
    type Pipe: BrokerPipe + Send + 'static;

    fn state_dir(&self) -> Result<PathBuf, String>;
    fn identity(&self) -> Result<String, String>;
    fn pipe_name(&self) -> Result<String, String>;
    fn allowed(&self) -> Result<(), String>;
    fn create(&self, name: &str) -> io::Result<Self::Pipe>;
    fn connect(&self, pipe: &Self::Pipe) -> io::Result<()>;
}

struct WindowsBroker;

impl BrokerEnvironment for WindowsBroker {
    type Pipe = File;

    fn state_dir(&self) -> Result<PathBuf, String> {
        jchtools_foundation::app_paths::state_dir()
    }

    fn identity(&self) -> Result<String, String> {
        identity()
    }

    fn pipe_name(&self) -> Result<String, String> {
        pipe_name()
    }

    fn allowed(&self) -> Result<(), String> {
        background_allowed()
    }

    fn create(&self, name: &str) -> io::Result<File> {
        create_pipe(name)
    }

    fn connect(&self, pipe: &File) -> io::Result<()> {
        connect_pipe_instance(pipe)
    }
}

enum BrokerOwner<F> {
    Hosted(Arc<HostedState>),
    Standalone(F),
}

impl<F: FnOnce(i32)> BrokerOwner<F> {
    fn host(&self) -> Option<&Arc<HostedState>> {
        match self {
            Self::Hosted(host) => Some(host),
            Self::Standalone(_) => None,
        }
    }

    fn finish(self) {
        match self {
            Self::Hosted(host) => host.stopped.store(true, Ordering::Release),
            Self::Standalone(exit) => exit(0),
        }
    }
}

fn serve_broker(
    broker: &impl BrokerEnvironment,
    ready: Option<HostStartup>,
    owner: BrokerOwner<impl FnOnce(i32) + Send + 'static>,
) -> Result<(), String> {
    run_broker(
        || broker.state_dir(),
        || broker.identity(),
        || broker.pipe_name(),
        || broker.allowed(),
        FileExt::try_lock_exclusive,
        |name, started| {
            let host = owner.host().cloned();
            let engine = host.as_ref().map_or_else(
                || Arc::new(Mutex::new(None)),
                |host| Arc::clone(&host.engine),
            );
            let stopping = host.as_ref().map_or_else(
                || Arc::new(AtomicBool::new(false)),
                |host| Arc::clone(&host.stopping),
            );
            let active_handlers = Arc::new(AtomicUsize::new(0));
            let watchdog = spawn_broker_watchdog(
                Arc::clone(&engine),
                Arc::clone(&stopping),
                Arc::clone(&active_handlers),
                started,
                host.is_some(),
                move || owner.finish(),
            );
            let result = accept_loop(
                broker,
                name,
                &engine,
                &stopping,
                &active_handlers,
                ready,
                host.as_deref(),
            );
            if let Some(host) = host {
                host.ready.store(false, Ordering::Release);
                stopping.store(true, Ordering::Release);
                tracing::warn!(
                    event = "xberg_host_listener_stopped",
                    active_handlers = active_handlers.load(Ordering::Acquire),
                    "监听结束，已撤销就绪，等待在途响应交付和引擎回收后交还会话锁"
                );
                watchdog.join().map_err(|_| "共享引擎回收线程异常退出")?;
            }
            result
        },
    )
}

fn exit_process(code: i32) {
    logging::flush_before_exit();
    std::process::exit(code);
}

fn run_broker(
    state_dir: impl FnOnce() -> Result<PathBuf, String>,
    identity: impl FnOnce() -> Result<String, String>,
    pipe_name: impl FnOnce() -> Result<String, String>,
    allowed: impl FnOnce() -> Result<(), String>,
    try_lock: impl FnOnce(&File) -> io::Result<()>,
    listen: impl FnOnce(&str, Instant) -> Result<(), String>,
) -> Result<(), String> {
    let span = logging::operation_span("xberg_runtime", "broker_serve");
    let _entered = span.enter();
    let started = Instant::now();
    let mut stage = "state_directory";
    tracing::info!(event = "xberg_broker_serve_started", "共享代理初始化开始");
    let result = (|| {
        let root = state_dir()?;
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        stage = "session_lock";
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(format!("xberg-{}.lock", identity()?)))
            .map_err(|e| e.to_string())?;
        match try_lock(&lock) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::debug!(
                    event = "xberg_broker_already_running",
                    "共享代理已在运行，本进程不重复启动"
                );
                return Ok(());
            }
            Err(e) => {
                tracing::error!(
                    event = "xberg_broker_lock_failed",
                    error_code = e.raw_os_error(),
                    "共享引擎锁失败"
                );
                return Err(format!("共享引擎锁失败：{e}"));
            }
        }
        let name = pipe_name()?;
        if let Err(error) = allowed() {
            tracing::warn!(
                event = "xberg_broker_start_blocked",
                reason = "tray_stopped",
                "共享代理被托盘退出标记阻止"
            );
            return Err(error);
        }
        tracing::info!(
            event = "xberg_broker_listening",
            pid = std::process::id(),
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理开始监听"
        );
        stage = "listener";
        listen(&name, started)
    })();
    if result.is_err() {
        tracing::error!(
            event = "xberg_broker_serve_failed",
            stage,
            elapsed_ms = logging::elapsed_ms(started),
            "共享代理服务失败"
        );
    }
    result
}

#[cfg(test)]
#[path = "server/tests.rs"]
mod tests;
