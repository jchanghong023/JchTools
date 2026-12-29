//! 统一后台中按需运行：一条采集线程持久化状态，至多一个上传在途。

use crate::{
    credentials, greene_trans::ClipboardFailure, history,
    queue::{replace_json, Queue},
    transfer, Phase, Status,
};
use jchtools_foundation::{app_exit, app_paths, logging};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND},
    System::{
        SystemInformation::{OSVERSIONINFOEXW, OSVERSIONINFOW},
        Threading::{CreateMutexExW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
    },
};

const POLL: Duration = Duration::from_secs(1);
const CLIENT_POLL: Duration = Duration::from_secs(15);
const START_TIMEOUT: Duration = Duration::from_secs(20);
const START_TIMEOUT_MESSAGE: &str =
    "WeLink 转发启动超时（20 秒），请检查 WeLink 和 GreeneTrans 后重试";
const LEASE_NAME: &str = r"Global\JchTools-WeLinkForwarding-v1";
const STOP_TIMEOUT: Duration = Duration::from_secs(220);
const STOP_TIMEOUT_MESSAGE: &str = "后台未确认停止，请稍后重试；未确认消息仍保留";

pub(super) struct Lease {
    _handle: OwnedHandle,
}

impl Lease {
    pub(super) fn try_acquire() -> Result<Option<Self>, String> {
        Self::named(LEASE_NAME)
    }

    fn occupied(name: &str) -> Result<bool, String> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: 名称以零终止；只打开现有对象，不创建或等待互斥体。
        let raw = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide.as_ptr()) };
        if !raw.is_null() {
            // SAFETY: 成功返回的句柄只接管一次，不延长独占对象的寿命。
            drop(unsafe { OwnedHandle::from_raw_handle(raw) });
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(code) if code == ERROR_FILE_NOT_FOUND.cast_signed() => Ok(false),
            Some(code) if code == ERROR_ACCESS_DENIED.cast_signed() => Ok(true),
            _ => {
                tracing::warn!(
                    event = "welink_lease_probe_failed",
                    error_code = error.raw_os_error(),
                    "无法确认本机转发状态"
                );
                Err("无法确认本机 WeLink 转发状态，请稍后重试".into())
            }
        }
    }

    pub(crate) fn named(name: &str) -> Result<Option<Self>, String> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let start = Instant::now();
        let request_id = logging::new_operation_id();
        tracing::debug!(event = "welink_lease_request", %request_id, attempt = 1, name, "申请 WeLink 整机独占");
        // SAFETY: wide 以零终止，默认安全描述符；对象存续由句柄维护，不使用线程所有权。
        let raw = unsafe {
            CreateMutexExW(
                std::ptr::null(),
                wide.as_ptr(),
                0,
                SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        let error = io::Error::last_os_error();
        let error_code = error.raw_os_error();
        let busy = if raw.is_null() {
            error_code == Some(ERROR_ACCESS_DENIED.cast_signed())
        } else {
            error_code == Some(ERROR_ALREADY_EXISTS.cast_signed())
        };
        tracing::debug!(event = "welink_lease_result", %request_id, attempt = 1, name, busy, acquired = !raw.is_null() && !busy, ?error_code, elapsed_ms = logging::elapsed_ms(start), "WeLink 独占请求结束");
        if raw.is_null() {
            return if busy {
                Ok(None)
            } else {
                Err(format!("无法确认本机转发独占：{error}"))
            };
        }
        // SAFETY: 成功的非空句柄只转交一次，竞争者也立即关闭自身句柄。
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let lease = Self { _handle: handle };
        Ok((!busy).then_some(lease))
    }
}

#[link(name = "ntdll")]
extern "system" {
    #[link_name = "RtlGetVersion"]
    fn rtl_get_version(info: *mut OSVERSIONINFOW) -> i32;
}

pub(crate) fn check_platform() -> Result<(), String> {
    // SAFETY: 结构是纯 C 布局；RtlGetVersion 按声明的大小填充输出。
    let mut version: OSVERSIONINFOEXW = unsafe { std::mem::zeroed() };
    version.dwOSVersionInfoSize =
        u32::try_from(std::mem::size_of_val(&version)).map_err(|_| "无法确认 Windows 版本")?;
    // SAFETY: 两种结构的共同前缀与 API 所需布局相同。
    let status = unsafe { rtl_get_version((&raw mut version).cast::<OSVERSIONINFOW>()) };
    tracing::debug!(
        event = "welink_platform_checked",
        status,
        build = version.dwBuildNumber,
        product_type = version.wProductType,
        "检查 WeLink 转发可用平台"
    );
    if status < 0
        || !cfg!(target_arch = "x86_64")
        || version.dwMajorVersion != 10
        || version.dwBuildNumber < 22_000
        || version.wProductType != 1
    {
        return Err("WeLink 黄区转发仅支持 Windows 11 x64".into());
    }
    Ok(())
}

fn root() -> Result<PathBuf, String> {
    queue_directory(&app_paths::state_dir()?, app_paths::read_group_dir)
}

// 调用时转发自身已经取得旧版兼容的整机独占租约，提交前不能有活动写者。
fn writable_root() -> Result<PathBuf, String> {
    queue_directory(&app_paths::state_dir()?, app_paths::group_dir)
}

fn queue_directory(
    state: &Path,
    select: impl FnOnce(&Path, app_paths::Group) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    Ok(select(state, app_paths::Group::WeLink)?.join("welink-forwarding"))
}

/// 由统一后台控制管道独占，不工作时不启动线程、不探测依赖。
#[derive(Default)]
pub struct Controller {
    run: Option<Arc<Run>>,
    foreign_busy: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Summary {
    last_message: Option<String>,
    last_upload: Option<String>,
    // 旧版 error 混有已恢复的采集和启动故障，不能据此判断当前待发问题。
    #[serde(default, rename = "pending_error")]
    error: Option<String>,
}

impl Summary {
    fn load(root: &Path) -> Self {
        let path = root.join("summary.json");
        match fs::read(path) {
            Ok(bytes) => {
                if let Ok(summary) = serde_json::from_slice(&bytes) {
                    return summary;
                }
                tracing::warn!(
                    event = "welink_summary_invalid",
                    "无法解析 WeLink 上次运行摘要"
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => tracing::warn!(
                event = "welink_summary_read_failed",
                error_code = error.raw_os_error(),
                "无法读取 WeLink 上次运行摘要"
            ),
        }
        Self::default()
    }

    fn save(&self, root: &Path) {
        if let Err(error) = replace_json(&root.join("summary.json"), self) {
            tracing::warn!(
                event = "welink_summary_write_failed",
                error_code = error.raw_os_error(),
                "无法保存 WeLink 运行摘要，不影响待发队列"
            );
        }
    }
}

fn publish_status(phase: Phase, has_error: bool) {
    use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey};
    let (status, reason) = match (phase, has_error) {
        (Phase::Stopped, true) => (Status::Failed, Some("WeLink 转发已异常停止")),
        (Phase::Stopped, false) => (Status::Pending, None),
        (Phase::Starting, _) => (Status::Starting, None),
        (Phase::Running, _) => (Status::Ready, None),
        (Phase::Batching | Phase::Uploading, _) => (Status::Working, None),
        (Phase::Retrying, _) => (Status::Ready, Some("等待重试，请在 WeLink 黄区转发页查看原因")),
        (Phase::Stopping, _) => (Status::Stopping, None),
        (Phase::Busy, _) => (Status::Unknown, Some("WeLink 已由本机其他会话持有")),
    };
    publish(CapabilityKey::WeLinkForwarding, status, reason);
}

fn busy_status() -> Status {
    Status {
        phase: Phase::Busy,
        error: Some("本机已有秒启工具箱的 WeLink 转发正在启动或运行".into()),
        ..Status::default()
    }
}

impl Controller {
    /// 总览只复核先前观察到的整机占用，不读取转发配置、队列或密钥。
    pub fn refresh_overview(&mut self) {
        match self.refresh_overview_with(|| Lease::occupied(LEASE_NAME)) {
            Ok(Some(false)) => {
                let has_error = self.run.as_ref().is_some_and(|run| run.snapshot().error.is_some());
                publish_status(Phase::Stopped, has_error);
            }
            Err(_) => jchtools_foundation::background_runtime::publish(
                jchtools_foundation::tool_catalog::CapabilityKey::WeLinkForwarding,
                jchtools_foundation::background_runtime::Status::Unknown,
                Some("无法确认本机 WeLink 转发占用，请稍后重试"),
            ),
            Ok(Some(true)) => publish_status(Phase::Busy, false),
            Ok(None) => (),
        }
    }

    fn refresh_overview_with(
        &mut self,
        occupied: impl FnOnce() -> Result<bool, String>,
    ) -> Result<Option<bool>, String> {
        if !self.foreign_busy {
            return Ok(None);
        }
        let busy = occupied()?;
        self.foreign_busy = busy;
        Ok(Some(busy))
    }

    pub fn command(&mut self, verb: &str) -> Result<String, String> {
        let started = Instant::now();
        let request_id = logging::new_operation_id();
        let _span =
            logging::operation_span_with_id("welink_forwarding", "control", &request_id).entered();
        let verb = match verb {
            "start" => "start",
            "status" => "status",
            "stop" => "stop",
            _ => return Err("不支持此 WeLink 后台请求".into()),
        };
        tracing::debug!(event = "welink_background_request", %request_id, attempt = 1, verb, "收到 WeLink 后台请求");
        let result = match verb {
            "start" => self.start(),
            "stop" => {
                if let Some(run) = &self.run {
                    run.request_stop();
                }
                self.snapshot()
            }
            _ => self.snapshot(),
        };
        match &result {
            Ok(status) => {
                tracing::debug!(event = "welink_background_response", %request_id, attempt = 1, verb, phase = ?status.phase, pending = status.pending, elapsed_ms = logging::elapsed_ms(started), "返回 WeLink 后台状态");
            }
            Err(error) => {
                tracing::warn!(event = "welink_background_failed", %request_id, attempt = 1, verb, %error, elapsed_ms = logging::elapsed_ms(started), "WeLink 后台请求失败");
            }
        }
        serde_json::to_string(&result?).map_err(|_| "无法返回 WeLink 后台状态".into())
    }

    fn snapshot(&mut self) -> Result<Status, String> {
        self.snapshot_with(root, || Lease::occupied(LEASE_NAME))
    }

    fn snapshot_with(
        &mut self,
        root: impl FnOnce() -> Result<PathBuf, String>,
        occupied: impl FnOnce() -> Result<bool, String>,
    ) -> Result<Status, String> {
        let completed = if let Some(run) = &self.run {
            let status = run.snapshot();
            if status.phase.active() {
                return Ok(status);
            }
            Some(status)
        } else {
            None
        };
        if occupied()? {
            self.run = None;
            self.foreign_busy = true;
            publish_status(Phase::Busy, false);
            return Ok(busy_status());
        }
        if std::mem::take(&mut self.foreign_busy) {
            publish_status(
                Phase::Stopped,
                completed.as_ref().is_some_and(|status| status.error.is_some()),
            );
        }
        let root = root()?;
        let status = match completed {
            Some(mut status) => {
                status.pending = Queue::stored_count(&root)?;
                status.group_name = None;
                // 本次启动失败仅在当前后台中保留，不能随第一次状态查询消失。
                if status.error.is_none() {
                    self.run = None;
                }
                status
            }
            None => Self::stored_status(&root)?,
        };
        Ok(status)
    }

    fn stored_status(root: &Path) -> Result<Status, String> {
        let Summary {
            last_message,
            last_upload,
            error,
        } = Summary::load(root);
        let pending = Queue::stored_count(root)?;
        Ok(Status {
            pending,
            last_message,
            last_upload,
            error: error.filter(|_| pending > 0),
            ..Status::default()
        })
    }

    fn start(&mut self) -> Result<Status, String> {
        self.start_with(
            check_platform,
            credentials::configured,
            Lease::try_acquire,
            writable_root,
            |run| forward(run, &WindowsForwarding),
        )
    }

    fn start_with(
        &mut self,
        platform: impl FnOnce() -> Result<(), String>,
        configured: impl FnOnce() -> Result<bool, String>,
        acquire: impl FnOnce() -> Result<Option<Lease>, String>,
        root: impl FnOnce() -> Result<PathBuf, String>,
        work: impl FnOnce(&Run) -> Result<(), String> + Send + std::panic::UnwindSafe + 'static,
    ) -> Result<Status, String> {
        if let Some(run) = &self.run {
            let status = run.snapshot();
            if status.phase.active() {
                return Ok(status);
            }
        }
        platform()?;
        if !configured()? {
            return Err("未配置 DB Key，请先在设置中保存 WeLink 数据库密钥".into());
        }
        let Some(lease) = acquire()? else {
            self.foreign_busy = true;
            publish_status(Phase::Busy, false);
            return Ok(busy_status());
        };
        if std::mem::take(&mut self.foreign_busy) {
            publish_status(Phase::Stopped, false);
        }
        let root = root()?;
        let mut status = Self::stored_status(&root)?;
        let last_error = status.error.take();
        status.phase = Phase::Starting;
        status.pid = Some(std::process::id());
        let run = Arc::new(Run::new(root, status.clone(), last_error));
        let owner = Arc::downgrade(&run);
        let lifetime = app_exit::listen_named_module("WeLink 黄区转发", move |phase| {
            let Some(run) = owner.upgrade() else {
                return Ok(Vec::new());
            };
            run.exit(phase)
        })?;
        publish_status(Phase::Starting, false);
        let worker = Arc::clone(&run);
        let span = tracing::Span::current();
        thread::Builder::new()
            .name("welink-forwarding".into())
            .spawn(move || {
                let _span = span.enter();
                tracing::info!(event = "welink_forwarding_started", "启动 WeLink 转发后台");
                let result = std::panic::catch_unwind(|| work(&worker))
                    .unwrap_or_else(|_| Err("WeLink 转发后台异常结束，未确认消息仍保留".into()));
                worker.finish(result, Some(lease));
                drop(lifetime);
            })
            .map_err(|error| format!("无法启动 WeLink 转发后台：{error}"))?;
        self.run = Some(run);
        Ok(status)
    }
}

struct Run {
    root: PathBuf,
    state: Arc<Mutex<RunState>>,
    wake: Condvar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CollectionFault {
    Client,
    Unsaved,
}

struct RunState {
    status: Status,
    start_deadline: Option<Instant>,
    stop: Option<Instant>,
    collection_fault: Option<CollectionFault>,
    pending_error: Option<String>,
}

impl RunState {
    // 查询状态和每个阻塞初始化步骤都检查期限，无需前台在线。
    fn expire_start(&mut self, now: Instant) {
        if let Some(deadline) = self.start_deadline.filter(|deadline| now >= *deadline) {
            self.start_deadline = None;
            self.stop = Some(deadline);
            self.status.phase = Phase::Stopping;
            self.status.error = Some(START_TIMEOUT_MESSAGE.into());
            publish_status(Phase::Stopping, true);
        }
    }

    fn summary(&self) -> Summary {
        Summary {
            last_message: self.status.last_message.clone(),
            last_upload: self.status.last_upload.clone(),
            error: self.pending_error.clone(),
        }
    }
}

impl Run {
    fn new(root: PathBuf, status: Status, last_error: Option<String>) -> Self {
        let start_deadline =
            (status.phase == Phase::Starting).then(|| Instant::now() + START_TIMEOUT);
        Self {
            root,
            state: Arc::new(Mutex::new(RunState {
                status,
                start_deadline,
                stop: None,
                collection_fault: None,
                pending_error: last_error,
            })),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RunState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn snapshot(&self) -> Status {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> Status {
        let mut state = self.lock();
        state.expire_start(now);
        let mut status = state.status.clone();
        if status.phase == Phase::Stopping
            && status.error.as_deref() != Some(START_TIMEOUT_MESSAGE)
            && state
                .stop
                .is_some_and(|stop| now.saturating_duration_since(stop) >= STOP_TIMEOUT)
        {
            status.error = Some(STOP_TIMEOUT_MESSAGE.into());
        }
        status
    }

    fn request_stop(&self) {
        let mut state = self.lock();
        let now = Instant::now();
        state.expire_start(now);
        if state.status.phase.active() && state.stop.is_none() {
            state.start_deadline = None;
            state.stop = Some(now);
            state.status.phase = Phase::Stopping;
            state.status.recovering_secs = None;
            publish_status(Phase::Stopping, false);
            tracing::info!(
                event = "welink_stop_requested",
                pending = state.status.pending,
                "停止 WeLink 转发，等待在途上传"
            );
            self.wake.notify_all();
        }
    }

    fn stopping(&self) -> bool {
        let mut state = self.lock();
        state.expire_start(Instant::now());
        state.stop.is_some()
    }

    fn ready(&self, pending: usize, group_name: &str) -> bool {
        let mut state = self.lock();
        state.expire_start(Instant::now());
        if state.stop.is_some() {
            return false;
        }
        state.start_deadline = None;
        state.status.phase = if pending == 0 {
            Phase::Running
        } else {
            Phase::Batching
        };
        state.status.pending = pending;
        state.status.group_name = Some(group_name.into());
        publish_status(state.status.phase, false);
        true
    }

    fn wait_tick(&self, duration: Duration) {
        let _waited = self
            .wake
            .wait_timeout_while(self.lock(), duration, |state| state.stop.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }

    // 只持久化最近时间和待发包自身的问题，不把客户端的临时状态写入摘要。
    fn update_state(&self, update: impl FnOnce(&mut RunState) -> bool) {
        let summary = {
            let mut state = self.lock();
            let save_summary = update(&mut state);
            if state.stop.is_some() {
                state.status.phase = Phase::Stopping;
                state.status.recovering_secs = None;
            }
            publish_status(state.status.phase, state.status.error.is_some());
            save_summary.then(|| state.summary())
        };
        if let Some(summary) = summary {
            summary.save(&self.root);
        }
    }

    fn finish(&self, result: Result<(), String>, lease: Option<Lease>) {
        let mut guard = self.lock();
        let state = &mut *guard;
        state.expire_start(Instant::now());
        state.start_deadline = None;
        state.status.recovering_secs = None;
        if state.status.error.as_deref() != Some(START_TIMEOUT_MESSAGE) {
            match result {
                Err(error) => {
                    tracing::error!(event = "welink_forwarding_failed", %error, "WeLink 转发后台停止");
                    state.status.error = Some(error);
                }
                Ok(()) if state.collection_fault == Some(CollectionFault::Unsaved) => {
                    state.status.error = Some("有新消息未保存，停止后不会自动补发".into());
                    tracing::warn!(event = "welink_stopped_with_unsaved_messages", "停止时仍有新消息未写入待发队列");
                }
                Ok(()) => state.status.error.clone_from(&state.pending_error),
            }
        }
        drop(lease);
        state.status.phase = Phase::Stopped;
        state.status.pid = None;
        publish_status(Phase::Stopped, state.status.error.is_some());
        tracing::info!(
            event = "welink_forwarding_stopped",
            pending = state.status.pending,
            "WeLink 转发已停止"
        );
        self.wake.notify_all();
    }

    fn exit(&self, phase: app_exit::Phase) -> Result<Vec<String>, String> {
        match phase {
            app_exit::Phase::Prepare => {
                let status = self.snapshot();
                if status.phase == Phase::Starting
                    || status.pending > 0
                    || matches!(status.phase, Phase::Uploading | Phase::Stopping)
                {
                    return Ok(vec!["WeLink 黄区转发（保留未确认消息）".into()]);
                }
            }
            app_exit::Phase::Stop => {
                self.request_stop();
                let state = self.lock();
                let remaining = state.stop.map_or(STOP_TIMEOUT, |stop| {
                    STOP_TIMEOUT.saturating_sub(stop.elapsed())
                });
                let (state, _) = self
                    .wake
                    .wait_timeout_while(state, remaining, |state| state.status.phase.active())
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.status.phase.active() {
                    tracing::error!(
                        event = "welink_stop_timeout",
                        "WeLink 转发未在期限内确认停止"
                    );
                    return Err(STOP_TIMEOUT_MESSAGE.into());
                }
            }
            app_exit::Phase::Cancel => (),
        }
        Ok(Vec::new())
    }
}

struct Source<'a, H = history::History> {
    key: &'a str,
    history: Option<H>,
    last_error: Option<String>,
    account: PathBuf,
    group: String,
    next_check: Instant,
}

impl<'a, D: history::ReadRows> Source<'a, history::History<D>> {
    fn open(key: &'a str, io: &impl Forwarding<Db = D>) -> Result<Self, String> {
        let history = io.open_history(key)?;
        Ok(Source {
            key,
            account: history.account.clone(),
            group: history.group.clone(),
            history: Some(history),
            last_error: None,
            next_check: io.now() + CLIENT_POLL,
        })
    }

    fn current(&mut self, io: &impl Forwarding<Db = D>) -> Result<&history::History<D>, String> {
        self.current_at(
            io.now(),
            || io.client_pid(),
            |key| io.open_history(key),
            |source| (&source.account, &source.group),
        )
    }
}

impl<H> Source<'_, H> {
    fn current_at(
        &mut self,
        now: Instant,
        client_pid: impl FnOnce() -> Result<Option<u32>, String>,
        open: impl FnOnce(&str) -> Result<H, String>,
        binding: impl FnOnce(&H) -> (&Path, &str),
    ) -> Result<&H, String> {
        if now >= self.next_check {
            self.next_check = now + CLIENT_POLL;
            self.history = None;
            // 同一进程可以换号或改群名，PID 不代表账号或群身份没变。
            let probe = client_pid().and_then(|pid| pid.map(|_| open(self.key)).transpose());
            match probe {
                Ok(Some(source)) => {
                    let (account, group) = binding(&source);
                    if self
                        .account
                        .as_os_str()
                        .eq_ignore_ascii_case(account.as_os_str())
                        && self.group == group
                    {
                        self.history = Some(source);
                        self.last_error = None;
                    } else {
                        self.last_error =
                            Some("WeLink 账号或群已变更，等待原账号和群恢复".into());
                    }
                }
                Err(error) => self.last_error = Some(error),
                // 客户端仍未出现时保留上次已知的失败原因。
                Ok(None) => {}
            }
        }
        self.history.as_ref().ok_or_else(|| {
            self.last_error
                .as_deref()
                .unwrap_or("等待 WeLink 恢复")
                .to_owned()
        })
    }
}

struct Flight {
    zip: PathBuf,
    worker: Option<JoinHandle<Result<(), ClipboardFailure>>>,
    result: Option<Result<(), ClipboardFailure>>,
}

impl Flight {
    fn start(
        zip: PathBuf,
        upload: impl FnOnce(&Path) -> Result<(), ClipboardFailure> + Send + 'static,
    ) -> Result<Self, String> {
        let target = zip.clone();
        let operation_id = jchtools_foundation::logging::new_operation_id();
        let span = tracing::info_span!(
            "welink_batch_upload",
            %operation_id,
            batch = ?target.file_name()
        );
        let _entered = span.clone().entered();
        tracing::info!(event = "welink_batch_upload_started", "开始上传本批次");
        let worker = thread::Builder::new()
            .name("welink-upload".into())
            .spawn(move || {
                let _span = span.enter();
                upload(&target)
            })
            .map_err(|error| {
                tracing::warn!(
                    event = "welink_upload_spawn_failed",
                    error_code = error.raw_os_error(),
                    "无法启动 WeLink 上传工作"
                );
                "无法启动 WeLink 上传工作，请稍后重试"
            })?;
        Ok(Self {
            zip,
            worker: Some(worker),
            result: None,
        })
    }

    fn settle(&mut self, wait: bool) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| wait || worker.is_finished())
        {
            if let Some(worker) = self.worker.take() {
                self.result = Some(
                    worker
                        .join()
                        .unwrap_or_else(|_| Err(ClipboardFailure::Unconfirmed("WeLink 上传工作异常结束".into()))),
                );
            }
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.settle(true);
    }
}

fn finish_upload(
    flight: &mut Option<Flight>,
    queue: &mut Queue,
    run: &Run,
    wait: bool,
) -> Result<Option<String>, String> {
    let Some(active) = flight.as_mut() else {
        return Ok(None);
    };
    active.settle(wait);
    let Some(result) = active.result.as_ref() else {
        return Ok(None);
    };
    let (report, error) = match result {
        Ok(()) => {
            if let Err(error) = queue.confirm(&active.zip) {
                tracing::error!(event = "welink_batch_confirmation_failed", batch = ?active.zip.file_name(), stage = "persist_confirmation", transfer_confirmed = true, queue_confirmed = false, reason = %error, "传输已确认，但未能更新待发状态");
                return Err(error);
            }
            ("上传成功", None)
        }
        Err(error) => {
            tracing::warn!(event = "welink_batch_not_confirmed", batch = ?active.zip.file_name(), stage = "transfer", queue_confirmed = false, decision = "preserve_queue", "未取得本批次传输确认，保留待发状态");
            match error {
                ClipboardFailure::Deferred(reason) => ("等待发送", Some((*reason).into())),
                ClipboardFailure::ClipboardBusy => ("未发出", Some("剪贴板正在被占用".into())),
                ClipboardFailure::NotStarted(reason) => ("未发出", Some(reason.clone())),
                ClipboardFailure::Rejected(reason) => ("上传被拒绝", Some(reason.clone())),
                ClipboardFailure::Unconfirmed(reason) => ("上传未确认", Some(reason.clone())),
            }
        }
    };
    run.update_state(|state| {
        state.pending_error.clone_from(&error);
        let status = &mut state.status;
        status.last_upload = Some(format!("{} {report}", now_label()));
        status.pending = queue.count();
        // 结算只证明本包的结果。退出确认期间可能暂不复查采集端。
        if state.collection_fault.is_some() {
            status.phase = Phase::Retrying;
            return true;
        }
        status.phase = if error.is_some() {
            Phase::Retrying
        } else if status.pending > 0 {
            Phase::Batching
        } else {
            Phase::Running
        };
        status.error.clone_from(&error);
        if automatic_upload_failure(error.as_deref()) {
            status.recovering_secs.get_or_insert(0);
        } else {
            status.recovering_secs = None;
        }
        true
    });
    *flight = None;
    Ok(error)
}

fn submit_if_running<C>(
    state: &Mutex<RunState>,
    launch: impl FnOnce() -> io::Result<C>,
) -> io::Result<C> {
    let state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.stop.is_some() || app_exit::paused() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        launch()
    }
}

fn now_label() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// External dependencies of the worker. The durable queue and batch format
/// belong to the worker and are shared by both adapters.
trait Forwarding {
    type Db: history::ReadRows;
    type Transmitter: Clone + Send + 'static;

    fn key(&self) -> Result<credentials::Secret, String>;
    fn transmitter(&self) -> Result<Self::Transmitter, String>;
    fn client_pid(&self) -> Result<Option<u32>, String>;
    fn open_history(&self, key: &str) -> Result<history::History<Self::Db>, String>;
    fn upload(
        transmitter: Self::Transmitter,
        path: &Path,
        state: &Mutex<RunState>,
    ) -> Result<(), ClipboardFailure>;
    fn paused(&self) -> bool;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wait(&self, run: &Run, duration: Duration) {
        run.wait_tick(duration);
    }
}

struct WindowsForwarding;

impl Forwarding for WindowsForwarding {
    type Db = history::NativeDatabase;
    type Transmitter = transfer::Transfer;

    fn key(&self) -> Result<credentials::Secret, String> {
        credentials::load()
    }

    fn transmitter(&self) -> Result<Self::Transmitter, String> {
        transfer::Transfer::configured()
    }

    fn client_pid(&self) -> Result<Option<u32>, String> {
        history::client_pid()
    }

    fn open_history(&self, key: &str) -> Result<history::History<Self::Db>, String> {
        history::History::open(key)
    }

    fn upload(
        transmitter: Self::Transmitter,
        path: &Path,
        state: &Mutex<RunState>,
    ) -> Result<(), ClipboardFailure> {
        transmitter.upload(path, |command| submit_if_running(state, || command.spawn()))
    }

    fn paused(&self) -> bool {
        app_exit::paused()
    }
}

fn automatic_client_failure(reason: &str) -> bool {
    !reason.starts_with("WeLink 账号或群已变更")
        && !reason.contains("找不到 redomp 群")
        && !reason.contains("发现多个 WeLink 历史账号")
        && !reason.contains("数据库组件")
        && !reason.starts_with("未配置 WeLink DB Key")
        && !reason.starts_with("WeLink DB Key 长度无效")
}

fn automatic_upload_failure(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| {
        !reason.starts_with("GreeneTrans 待发包")
            && !reason.starts_with("无法启动 GreeneTrans")
            && reason != "上传在启动前已停止"
    })
}

#[derive(Default)]
struct UploadRetry {
    error: Option<String>,
    since: Option<Instant>,
    next: Option<Instant>,
    delay: Duration,
}

impl UploadRetry {
    fn settled(&mut self, now: Instant, error: Option<String>) {
        if error.is_none() {
            *self = Self::default();
            return;
        }
        self.delay = (self.delay * 2).clamp(Duration::from_secs(5), Duration::from_secs(30));
        self.next = Some(now + self.delay);
        if automatic_upload_failure(error.as_deref()) {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
        self.error = error;
    }
}

// 错误归属由失败步骤决定，不能把队列写入失败当作客户端断线。
enum Stage {
    Client,
    Saving,
    Pending,
    Local,
}

fn forward<F: Forwarding>(run: &Run, io: &F) -> Result<(), String> {
    if run.stopping() {
        return Ok(());
    }
    create_state_dir(&run.root)?;
    if run.stopping() {
        return Ok(());
    }
    let secret = io.key()?;
    if run.stopping() {
        return Ok(());
    }
    let transfer = io.transmitter()?;
    if run.stopping() {
        return Ok(());
    }
    io.client_pid()?.ok_or("请先启动并登录 WeLink")?;
    if run.stopping() {
        return Ok(());
    }
    let mut source = Source::open(secret.as_str().trim(), io)?;
    if run.stopping() {
        return Ok(());
    }
    let history = source.current(io)?;
    let mut cursor = history.tail()?;
    if run.stopping() {
        return Ok(());
    }
    let mut queue = Queue::open(&run.root, &history.account, &history.group)?;
    if !run.ready(queue.count(), &history.group_name) {
        return Ok(());
    }
    tracing::info!(event = "welink_ready", account_path = %source.account.display(), group = %source.group, cursor, pending = queue.count(), "WeLink 转发已就绪");
    let begin = io.now();
    let mut in_flight = None;
    let mut retry = UploadRetry::default();
    let mut client_since = None;
    while !run.stopping() {
        let tick = io.now();
        let mut stage = Stage::Local;
        let mut paused = false;
        let result = (|| {
            if in_flight.is_some() {
                stage = Stage::Pending;
                let failure = finish_upload(&mut in_flight, &mut queue, run, false)?;
                if in_flight.is_none() {
                    retry.settled(io.now(), failure);
                }
            }
            paused = io.paused();
            if paused || run.stopping() {
                return Ok(());
            }
            stage = Stage::Client;
            let history = source.current(io)?;
            if run.stopping() {
                return Ok(());
            }
            if collect(
                &mut queue,
                &mut cursor,
                || io.now() - begin,
                |cursor| {
                    let ids = history.after(cursor)?;
                    stage = Stage::Saving;
                    Ok(if run.stopping() { Vec::new() } else { ids })
                },
            )? {
                run.update_state(|state| {
                    state.collection_fault = None;
                    state.status.last_message = Some(now_label());
                    state.status.pending = queue.count();
                    true
                });
            }
            // 退避只限制再次提交，采集与待发落盘仍按秒执行。
            if in_flight.is_none()
                && retry.next.is_none_or(|next| io.now() >= next)
                && !run.stopping()
            {
                stage = Stage::Pending;
                let zip = queue.pack(io.now() - begin, |ids, path| {
                    transfer::pack(&history.account, &history.messages(ids)?, path)
                })?;
                stage = Stage::Local;
                if let Some(zip) = zip {
                    // 与停止标记在同一锁下判断；退出确认期间也不新开上传。
                    let mut state = run.lock();
                    if state.stop.is_none() && !io.paused() {
                        let transmitter = transfer.clone();
                        let gate = Arc::clone(&run.state);
                        in_flight = Some(Flight::start(zip, move |path| {
                            F::upload(transmitter, path, &gate)
                        })?);
                        state.status.phase = Phase::Uploading;
                    }
                }
            }
            Ok::<(), String>(())
        })();
        // 暂停时未复查客户端，不能据此宣告故障已恢复。
        if paused {
            io.wait(run, POLL.saturating_sub(io.now() - tick));
            continue;
        }
        let pending = queue.count();
        let now = io.now();
        let error = result.err();
        let since = if error.is_none() {
            client_since = None;
            retry.since
        } else if matches!(stage, Stage::Client)
            && error.as_deref().is_some_and(automatic_client_failure)
        {
            Some(*client_since.get_or_insert(now))
        } else {
            client_since = None;
            None
        };
        let collection_fault = match stage {
            Stage::Saving if error.is_some() => Some(CollectionFault::Unsaved),
            Stage::Client if error.is_some() => Some(CollectionFault::Client),
            _ => None,
        };
        let pending_problem = error.is_some() && matches!(stage, Stage::Pending);
        let error = error.as_ref().or(retry.error.as_ref());
        run.update_state(|state| {
            // 只有采集记录确实落盘才能清除未保存标记，断线或停止都不能代替。
            if state.collection_fault != Some(CollectionFault::Unsaved) {
                state.collection_fault = collection_fault;
            }
            let status = &mut state.status;
            let phase = if in_flight.is_some() {
                Phase::Uploading
            } else if error.is_some() {
                Phase::Retrying
            } else if pending > 0 {
                Phase::Batching
            } else {
                Phase::Running
            };
            if status.error.as_ref() != error && error.is_some() {
                tracing::warn!(
                    event = "welink_forwarding_retrying",
                    ?error,
                    pending,
                    "WeLink 转发遇到异常，等待重试"
                );
            }
            let group_name = source
                .history
                .as_ref()
                .map(|history| history.group_name.as_str());
            if status.group_name.as_deref() != group_name {
                status.group_name = group_name.map(str::to_owned);
            }
            status.phase = phase;
            status.pending = pending;
            if status.error.as_ref() != error {
                status.error = error.cloned();
            }
            status.recovering_secs = since.map(|start| now.saturating_duration_since(start).as_secs());
            if pending_problem && state.pending_error != status.error {
                state.pending_error.clone_from(&status.error);
                return true;
            }
            false
        });
        io.wait(run, POLL.saturating_sub(io.now() - tick));
    }
    if let Some(error) = finish_upload(&mut in_flight, &mut queue, run, true)? {
        tracing::warn!(event = "welink_inflight_unconfirmed", %error, "停止时上传未确认，保留原包");
    }
    Ok(())
}

/// 采集成功并写盘后才移动游标。每次启动的游标来自当前库尾，不补扫停机区间。
fn collect(
    queue: &mut Queue,
    cursor: &mut u64,
    now: impl FnOnce() -> Duration,
    after: impl FnOnce(u64) -> Result<Vec<u64>, String>,
) -> Result<bool, String> {
    let ids = after(*cursor)?;
    let Some(&last) = ids.last() else {
        return Ok(false);
    };
    queue.append(&ids, now)?;
    *cursor = last;
    Ok(true)
}

fn create_state_dir(root: &Path) -> Result<(), String> {
    let request_id = logging::new_operation_id();
    let started = Instant::now();
    tracing::debug!(event = "welink_state_dir_request", %request_id, attempt = 1, path = %root.display(), "准备 WeLink 待发状态目录");
    let result = fs::create_dir_all(root);
    match &result {
        Ok(()) => {
            tracing::debug!(event = "welink_state_dir_result", %request_id, attempt = 1, path = %root.display(), elapsed_ms = logging::elapsed_ms(started), "WeLink 待发状态目录就绪");
        }
        Err(error) => {
            tracing::warn!(event = "welink_state_dir_result", %request_id, attempt = 1, path = %root.display(), error_code = error.raw_os_error(), elapsed_ms = logging::elapsed_ms(started), "无法创建 WeLink 待发状态目录");
        }
    }
    result.map_err(|_| "无法创建 WeLink 待发状态目录，请检查权限和磁盘空间".into())
}

#[cfg(test)]
mod forwarding_tests;
#[cfg(test)]
mod tests;
