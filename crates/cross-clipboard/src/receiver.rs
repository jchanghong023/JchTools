//! 接收队列和最近结果归统一后台。关闭窗口不影响检测或交付。
use super::{
    convert::{SCENE_BUSY, TEMPORARY_CONVERSION},
    lock_configuration, render, settings_path, transport::{self, Items}, write_clipboard,
    write_clipboard_with_commit, Delivery, Item, Settings, INTERVAL,
};

#[cfg(test)]
mod tests;
use jchtools_foundation::{
    app_exit::{self, Phase},
    logging,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ReceiveStatus {
    pub status: String,
    pub error: String,
    pub entries: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReceiveLog {
    pub id: String,
    pub at: i64,
    pub time: String,
    pub result: String,
    pub summary: String,
    pub details: Vec<String>,
    pub size: String,
    pub elapsed: String,
    pub can_copy: bool,
}

impl ReceiveLog {
    pub fn control_json(&self) -> Result<Arc<str>, String> {
        let mut preview;
        let row = if let Some((boundary, _)) = self.summary.char_indices().nth(400) {
            // 长错误也要能从详情读全，摘要仅供列表预览。
            preview = self.clone();
            if !self.can_copy && !self.details.contains(&self.summary) {
                preview.details.push(self.summary.clone());
            }
            preview.summary.truncate(boundary);
            &preview
        } else {
            self
        };
        serde_json::to_string(row)
            .map(Arc::from)
            .map_err(|error| error.to_string())
    }
}

struct Record {
    row: ReceiveLog,
    encoded: Option<Arc<str>>,
    body: Option<Arc<String>>,
}

struct View {
    instance: String,
    status: String,
    error: String,
    configuration_error: Option<String>,
    records: VecDeque<Record>,
    sequence: u64,
    jobs: usize,
}

impl Default for View {
    fn default() -> Self {
        Self {
            instance: logging::new_operation_id(),
            status: String::new(),
            error: String::new(),
            configuration_error: None,
            records: VecDeque::new(),
            sequence: 0,
            jobs: 0,
        }
    }
}

const INTERRUPTED_NOTICE: &str =
    "上次接收是否已写入剪贴板无法确认，未自动重试；如有需要，请让发送方重发";

impl View {
    fn interrupted(&mut self, started: Instant, oid: &str) {
        tracing::warn!(
            event = "cross_clipboard_delivery_interrupted",
            oid,
            "接收结果不确定，保护当前剪贴板，不自动重放"
        );
        self.record(started, Err(INTERRUPTED_NOTICE.into()));
        self.status = "上次接收不确定，可请对方重发".into();
    }

    fn record(&mut self, started: Instant, result: Result<Received, String>) {
        self.record_details(started, result, Vec::new());
    }

    fn record_details(
        &mut self,
        started: Instant,
        result: Result<Received, String>,
        mut details: Vec<String>,
    ) {
        let now = chrono::Local::now();
        let action = match &result {
            Ok(received) if !received.warnings.is_empty() => "接收部分成功",
            Ok(_) => "接收成功",
            Err(_) => "接收失败",
        };
        let (body, summary, size) = match result {
            Ok(received) => {
                self.status = format!(
                    "{}  {action}，{} B，已写入剪贴板",
                    now.format("%H:%M:%S"),
                    received.text.len()
                );
                self.error = received.warnings.join("；");
                details = received.warnings;
                let summary = received
                    .text
                    .chars()
                    .take(50)
                    .collect::<String>()
                    .replace(['\r', '\n', '\t'], " ");
                let size = format!("{} B", received.text.len());
                (Some(Arc::new(received.text)), summary, size)
            }
            Err(error) => {
                self.status = "本轮接收结束，未写入剪贴板".into();
                self.error = format!("{action}：{error}");
                if self.records.front().is_some_and(|record| {
                    record.row.result == action && record.row.summary == error && record.row.details == details
                }) {
                    self.records.pop_front();
                }
                (None, error, String::new())
            }
        };
        self.sequence = self.sequence.wrapping_add(1);
        let elapsed = started.elapsed().as_millis();
        tracing::info!(event = "cross_clipboard_finished", outcome = action, detail_count = details.len(), elapsed_ms = %elapsed, "跨机剪贴板接收结束");
        self.records.push_front(Record {
            encoded: None,
            row: ReceiveLog {
                id: format!("{}-{}", self.instance, self.sequence),
                at: now.timestamp_millis(),
                time: now.format("%H:%M:%S").to_string(),
                result: action.into(),
                summary,
                details,
                size,
                elapsed: format!("{elapsed} ms"),
                can_copy: body.is_some(),
            },
            body,
        });
        self.records.truncate(10);
    }
}

struct Received {
    text: String,
    warnings: Vec<String>,
}

enum Receipt {
    Written(Received),
    Interrupted,
    AlreadyReceived,
    Rejected(Vec<String>),
    Deferred,
}

// 仅记录本进程明确未写入、但无法撤销磁盘待接收记录的消息。
type FailedWrites = Mutex<BTreeMap<String, String>>;

enum Event {
    Reload(mpsc::SyncSender<Result<(), String>>),
    Stop,
    Checked(u64, Instant, Result<Items, String>),
    Delivered(u64, Instant, String, Result<Receipt, String>),
}

pub struct Receiver {
    events: mpsc::Sender<Event>,
    view: Arc<Mutex<View>>,
    closed: Arc<Mutex<bool>>,
}

struct ExitHandler {
    events: mpsc::Sender<Event>,
    view: Arc<Mutex<View>>,
    closed: Arc<Mutex<bool>>,
}

impl ExitHandler {
    fn handle(&self, phase: Phase) -> Result<Vec<String>, String> {
        match phase {
            Phase::Prepare if lock(&self.view).jobs != 0 => {
                return Ok(vec!["跨机剪贴板接收".into()]);
            }
            Phase::Stop => {
                *lock(&self.closed) = true;
                let _ = self.events.send(Event::Stop);
            }
            Phase::Prepare | Phase::Cancel => {}
        }
        Ok(Vec::new())
    }
}

impl Receiver {
    pub fn start(root: PathBuf) -> Result<Self, String> {
        Self::start_with(move || settings_path(&root), |exit| {
            app_exit::listen_named_module("跨机剪贴板接收", move |phase| exit.handle(phase))
        })
    }

    fn start_with<L: Send + 'static>(
        path: impl FnMut() -> Result<PathBuf, String> + Send + 'static,
        register: impl FnOnce(ExitHandler) -> Result<L, String>,
    ) -> Result<Self, String> {
        let (events, queue) = mpsc::channel();
        let view = Arc::new(Mutex::new(View::default()));
        let closed = Arc::new(Mutex::new(false));
        let worker = Loop {
            events: events.clone(),
            view: Arc::clone(&view),
            closed: Arc::clone(&closed),
            path: PathBuf::new(),
            resolve_path: Some(Box::new(path)),
            settings: Settings::default(),
            rejected: None,
            failed_writes: Arc::default(),
            reading: false,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            delivery: None,
            next: None,
        };
        let lifetime = register(ExitHandler {
            events: events.clone(),
            view: Arc::clone(&view),
            closed: Arc::clone(&closed),
        })?;
        std::thread::Builder::new()
            .name("clipboard-receiver".into())
            .spawn(move || {
                let _lifetime = lifetime;
                worker.run(&queue);
            })
            .map_err(|error| format!("无法启动剪贴板接收：{error}"))?;
        Ok(Self {
            events,
            view,
            closed,
        })
    }

    pub fn reload(&self) -> Result<(), String> {
        let (reply, waiting) = mpsc::sync_channel(1);
        self.events.send(Event::Reload(reply)).map_err(|_| "剪贴板接收已停止")?;
        waiting
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "未收到剪贴板配置应用回执")?
    }

    pub fn status(&self) -> ReceiveStatus {
        let view = lock(&self.view);
        ReceiveStatus {
            status: view.status.clone(),
            error: view.configuration_error.as_ref().unwrap_or(&view.error).clone(),
            entries: view.records.iter().map(|record| record.row.id.clone()).collect(),
        }
    }

    pub fn log(&self, id: &str) -> Result<Arc<str>, String> {
        let mut view = lock(&self.view);
        let record = view
            .records
            .iter_mut()
            .find(|record| record.row.id == id)
            .ok_or("剪贴板日志已失效")?;
        // 日志行不可变，续读各帧时不重复序列化整批详情。
        if let Some(json) = &record.encoded {
            return Ok(Arc::clone(json));
        }
        let json = record.row.control_json()?;
        record.encoded = Some(Arc::clone(&json));
        Ok(json)
    }

    pub fn copy(&self, id: &str) -> Result<(), String> {
        let body = lock(&self.view)
            .records
            .iter()
            .find(|record| record.row.id == id)
            .and_then(|record| record.body.clone())
            .ok_or("日志内容已失效")?;
        write_clipboard(&body, &AtomicBool::new(false), &self.closed)
    }
}

struct Loop {
    events: mpsc::Sender<Event>,
    view: Arc<Mutex<View>>,
    closed: Arc<Mutex<bool>>,
    path: PathBuf,
    resolve_path: Option<Box<dyn FnMut() -> Result<PathBuf, String> + Send>>,
    settings: Settings,
    rejected: Option<String>,
    failed_writes: Arc<FailedWrites>,
    reading: bool,
    generation: u64,
    cancel: Arc<AtomicBool>,
    delivery: Option<Delivery>,
    next: Option<Instant>,
}

impl Loop {
    fn publish_status(&self) {
        use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey};
        let closed = *lock(&self.closed);
        let view = lock(&self.view);
        let (status, reason) = if closed {
            (Status::Stopping, None)
        } else if view.jobs > 0 {
            (Status::Working, None)
        } else if view.configuration_error.is_some() || !view.error.is_empty() {
            (Status::Failed, Some("接收检查或交付存在异常"))
        } else if self.settings.repository.is_empty() {
            (Status::Disabled, Some("未配置接收仓库"))
        } else if self.settings.paused {
            (Status::Disabled, Some("已暂停自动接收"))
        } else {
            (Status::Ready, None)
        };
        publish(CapabilityKey::CrossClipboardReceive, status, reason);
    }

    fn run(mut self, queue: &mpsc::Receiver<Event>) {
        use jchtools_foundation::{background_runtime::attach, tool_catalog::CapabilityKey};
        let mut attached = self.refresh().ok().and_then(|()| attach(CapabilityKey::CrossClipboardReceive));
        loop {
            self.publish_status();
            if *lock(&self.closed) && lock(&self.view).jobs == 0 {
                return;
            }
            let received = match self.next {
                Some(at) => queue.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => queue
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(Event::Reload(reply)) => {
                    let applied = self.refresh();
                    if applied.is_ok() && attached.is_none() {
                        attached = attach(CapabilityKey::CrossClipboardReceive);
                    }
                    let _ = reply.send(applied);
                }
                Ok(Event::Stop) => {
                    self.next = None;
                    self.cancel.store(true, Ordering::Release);
                    self.cancel_delivery();
                }
                Ok(Event::Checked(generation, started, result)) => {
                    if generation == self.generation && !*lock(&self.closed) {
                        self.reading = false;
                        match result {
                            Ok(Some((oid, Ok(items)))) => self.deliver(started, oid, items),
                            Ok(Some((oid, Err(error)))) => {
                                tracing::warn!(%oid, outcome = "invalid_message", "已拒绝无效剪贴板提交");
                                self.rejected = Some(oid);
                                lock(&self.view).record(started, Err(error));
                            }
                            Err(error) => {
                                tracing::warn!(outcome = "check_failed", "检查接收失败，稍后重试");
                                lock(&self.view).record(started, Err(error));
                            }
                            Ok(None) => {
                                let mut view = lock(&self.view);
                                if view
                                    .error
                                    .strip_prefix("接收失败：")
                                    .is_some_and(|error| error != INTERRUPTED_NOTICE)
                                {
                                    view.error.clear();
                                }
                            }
                        }
                    }
                    // 转换接手后再释放检查的活动租约，退出预检不应看见虚假的空闲。
                    lock(&self.view).jobs -= 1;
                }
                Ok(Event::Delivered(generation, started, oid, result)) => {
                    lock(&self.view).jobs -= 1;
                    if generation == self.generation
                        && self.delivery.as_ref().is_some_and(|entry| {
                            entry.oid == oid && !entry.cancel.load(Ordering::Acquire)
                        })
                    {
                        self.delivery = None;
                        let key = self.settings.key();
                        let mut view = lock(&self.view);
                        match result {
                            Ok(Receipt::Written(received)) => {
                                self.settings.pending.remove(&key);
                                self.settings.received.insert(key, oid);
                                view.record(started, Ok(received));
                            }
                            Ok(Receipt::Interrupted) => {
                                view.interrupted(started, &oid);
                                self.settings.pending.insert(key, oid);
                            }
                            Ok(Receipt::AlreadyReceived) => {
                                self.settings.received.insert(key, oid);
                                view.status = "等待新内容".into();
                            }
                            Ok(Receipt::Rejected(details)) => {
                                tracing::warn!(%oid, outcome = "no_convertible_content", detail_count = details.len(), "消息未产生可交付文字");
                                self.rejected = Some(oid);
                                let summary = if let [detail] = details.as_slice() {
                                    detail.clone()
                                } else {
                                    "本批次没有可写入剪贴板的内容，请查看收发日志".into()
                                };
                                view.record_details(started, Err(summary), details);
                            }
                            Ok(Receipt::Deferred) => {
                                tracing::info!(%oid, outcome = "conversion_deferred", "本批次等待本地转换条件恢复");
                                view.status = "本地转换暂不可用，稍后重试接收".into();
                            }
                            Err(error) => {
                                tracing::warn!(%oid, outcome = "delivery_failed", "未完成剪贴板交付，稍后重试");
                                view.record(started, Err(error));
                            }
                        }
                    } else {
                        tracing::info!(%oid, outcome = "superseded", "已废弃旧接收任务的结果");
                        if generation == self.generation
                            && self.delivery.as_ref().is_some_and(|entry| entry.oid == oid)
                        {
                            self.delivery = None;
                            let mut view = lock(&self.view);
                            if view.status.starts_with("正在后台处理") {
                                view.status = "等待最新内容".into();
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.next = Some(Instant::now() + INTERVAL);
                    if !app_exit::paused() && self.refresh().is_ok() {
                        if attached.is_none() {
                            attached = attach(CapabilityKey::CrossClipboardReceive);
                        }
                        if !self.reading && !self.settings.paused && !self.settings.repository.is_empty() {
                            self.next = Some(Instant::now() + INTERVAL);
                            self.check();
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn cancel_delivery(&mut self) {
        let _commit = lock(&self.closed);
        self.delivery = None;
    }

    fn load_settings(&mut self) -> Result<Settings, String> {
        // 目录迁移也可能暂时无法获得跨进程锁，由同一接收循环定时重试。
        if let Some(resolve) = &mut self.resolve_path {
            self.path = resolve()?;
            self.resolve_path = None;
        }
        Settings::load(&self.path)
    }

    fn refresh(&mut self) -> Result<(), String> {
        if *lock(&self.closed) {
            return Err("剪贴板接收已停止".into());
        }
        let setting = self.load_settings().inspect_err(|error| {
            tracing::warn!(event = "cross_clipboard_load_failed", path = %self.path.display(),
                %error, retry_ms = %INTERVAL.as_millis(), "读取接收配置失败，稍后重试");
            lock(&self.view).configuration_error = Some(error.clone());
            self.next = Some(Instant::now() + INTERVAL);
        })?;
        if lock(&self.view).configuration_error.take().is_some() {
            tracing::info!(event = "cross_clipboard_load_recovered", path = %self.path.display(),
                configured = !setting.repository.is_empty(), paused = setting.paused, "读取接收配置已恢复");
        }
        if setting.repository != self.settings.repository
            || setting.paused != self.settings.paused
            || setting.revision != self.settings.revision
        {
            self.settings = setting;
            self.rejected = None;
            std::mem::take(&mut self.cancel).store(true, Ordering::Release);
            self.cancel_delivery();
            self.generation = self.generation.wrapping_add(1);
            self.reading = false;
            self.next = if self.settings.repository.is_empty() {
                None
            } else if self.settings.paused {
                Some(Instant::now() + INTERVAL)
            } else {
                Some(Instant::now())
            };
            let mut view = lock(&self.view);
            view.error.clear();
            if !self.settings.paused && !self.settings.repository.is_empty() {
                if let Some(oid) = self.interrupted(&self.settings.key()) {
                    view.interrupted(Instant::now(), oid);
                    return Ok(());
                }
            }
            view.status = if self.settings.repository.is_empty() {
                "未配置仓库"
            } else if self.settings.paused {
                "已暂停自动接收"
            } else {
                "等待新内容"
            }
            .into();
        } else if self.settings.repository.is_empty() {
            self.next = None;
            let mut view = lock(&self.view);
            if view.status.is_empty() {
                view.status = "未配置仓库".into();
            }
        }
        Ok(())
    }

    fn interrupted(&self, key: &str) -> Option<&String> {
        let pending = self.settings.pending.get(key)?;
        (lock(&self.failed_writes).get(key) != Some(pending)).then_some(pending)
    }

    fn check(&mut self) {
        self.reading = true;
        let started = Instant::now();
        let repository = self.settings.repository.clone();
        let key = self.settings.key();
        let last = self.settings.received.get(&key).cloned();
        let interrupted = self.interrupted(&key).cloned();
        let rejected = self.rejected.clone();
        let cancel = Arc::clone(&self.cancel);
        let closed = Arc::clone(&self.closed);
        let active = self
            .delivery
            .as_ref()
            .map(|entry| (entry.oid.clone(), Arc::clone(&entry.cancel)));
        let generation = self.generation;
        self.dispatch(move || {
            let result = check_items(
                active,
                &closed,
                || transport::latest(&repository, &cancel),
                || {
                    transport::receive(
                        &repository,
                        |id| last.as_deref() == Some(id) || interrupted.as_deref() == Some(id)
                            || rejected.as_deref() == Some(id),
                        &cancel,
                    )
                },
            );
            Event::Checked(generation, started, result)
        });
    }

    fn deliver(&mut self, started: Instant, oid: String, items: Vec<Item>) {
        self.cancel_delivery();
        let cancel = Arc::new(AtomicBool::new(false));
        self.delivery = Some(Delivery {
            oid: oid.clone(),
            cancel: Arc::clone(&cancel),
        });
        lock(&self.view).status = format!("正在后台处理 {} 项…", items.len());
        let path = self.path.clone();
        let repository = self.settings.repository.clone();
        let revision = self.settings.revision;
        let closed = Arc::clone(&self.closed);
        let failed_writes = Arc::clone(&self.failed_writes);
        let generation = self.generation;
        self.dispatch(move || {
            tracing::info!(%oid, count = items.len(), "开始转换已验证的剪贴板提交");
            let result = deliver(
                &path,
                (&repository, revision),
                &oid,
                items,
                &cancel,
                &closed,
                &failed_writes,
            );
            Event::Delivered(generation, started, oid, result)
        });
    }

    fn dispatch(&self, job: impl FnOnce() -> Event + Send + 'static) {
        lock(&self.view).jobs += 1;
        let events = self.events.clone();
        let span = logging::operation_span("cross_clipboard", "receive");
        std::thread::spawn(move || {
            let _entered = span.enter();
            let _ = events.send(job());
        });
    }
}

fn check_items(
    active: Option<(String, Arc<AtomicBool>)>,
    closed: &Mutex<bool>,
    latest: impl FnOnce() -> Result<Option<String>, String>,
    receive: impl FnOnce() -> Result<Items, String>,
) -> Result<Items, String> {
    if let Some((id, cancel_old)) = active {
        if latest()?.as_deref() == Some(&id) {
            return Ok(None);
        }
        let _commit = lock(closed);
        cancel_old.store(true, Ordering::Release);
        tracing::info!(oid = %id, outcome = "superseded", "远端已变更，废弃旧转换");
    }
    receive()
}

fn deliver(
    path: &Path,
    (repository, revision): (&str, u64),
    id: &str,
    items: Vec<Item>,
    cancel: &AtomicBool,
    closed: &Mutex<bool>,
    failed_writes: &FailedWrites,
) -> Result<Receipt, String> {
    let (text, mut warnings) = match render(items, cancel) {
        Ok(output) => output,
        Err(error) if error == SCENE_BUSY || error == TEMPORARY_CONVERSION => {
            return Ok(Receipt::Deferred);
        }
        Err(error) => return Err(error),
    };
    let _guard = lock_configuration(path)?;
    let mut current = Settings::load(path)?;
    if current.repository != repository
        || current.revision != revision
        || current.paused
        || cancel.load(Ordering::Acquire)
        || *lock(closed)
    {
        return Err("已取消接收".into());
    }

    let key = current.key();
    if current.received.get(&key).is_some_and(|seen| seen == id) {
        return Ok(Receipt::AlreadyReceived);
    }
    if current.pending.get(&key).is_some_and(|pending| pending == id)
        && !lock(failed_writes).get(&key).is_some_and(|failed| failed == id)
    {
        return Ok(Receipt::Interrupted);
    }

    if text.is_empty() || text.contains('\0') {
        if warnings.is_empty() {
            warnings.push("没有可写入的文字或包含空字符，原剪贴板未改动".into());
        }
        return Ok(Receipt::Rejected(warnings));
    }

    let previous = current.pending.insert(key.clone(), id.into());
    save_progress(&current, path, id, "prepare")
        .map_err(|error| format!("暂时无法记录待接收消息，保持剪贴板不变，稍后重试：{error}"))?;

    let result = write_clipboard_with_commit(&text, cancel, closed, || {
        current.pending.remove(&key);
        lock(failed_writes).remove(&key);
        current.received.insert(key.clone(), id.into());
        if let Err(error) = save_progress(&current, path, id, "confirm") {
            warnings.push(format!("已复制，无法保存接收结果；重启后不会自动重试：{error}"));
        }
    });
    match result {
        Ok(()) => Ok(Receipt::Written(Received { text, warnings })),
        Err(error) => {
            current.pending.remove(&key);
            lock(failed_writes).remove(&key);
            if let Some(previous) = previous.filter(|pending| pending != id) {
                current.pending.insert(key.clone(), previous);
            }
            if save_progress(&current, path, id, "rollback").is_err() {
                lock(failed_writes).insert(key, id.into());
            }
            Err(error)
        }
    }
}

fn save_progress(settings: &Settings, path: &Path, oid: &str, stage: &str) -> std::io::Result<()> {
    let start = Instant::now();
    tracing::info!(event = "cross_clipboard_progress_started", %oid, stage, "开始保存剪贴板接收进度");
    let result = settings.save(path);
    let elapsed_ms = start.elapsed().as_millis();
    match &result {
        Ok(()) => tracing::info!(
            event = "cross_clipboard_progress_saved", %oid, stage, %elapsed_ms,
            "接收进度已保存"
        ),
        Err(error) => tracing::warn!(
            event = "cross_clipboard_progress_save_failed", %oid, stage, %elapsed_ms,
            error_type = ?error.kind(), error_code = ?error.raw_os_error(),
            "无法保存剪贴板接收进度"
        ),
    }
    result
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
