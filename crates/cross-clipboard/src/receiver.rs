//! 接收队列和最近结果归统一后台。关闭窗口不影响检测或交付。
use super::{
    lock_configuration, render, transport, write_clipboard, Delivery, Item, Settings, INTERVAL,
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
    time::Instant,
};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ReceiveStatus {
    pub status: String,
    pub error: String,
    pub entries: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReceiveLog {
    pub id: u64,
    pub at: i64,
    pub time: String,
    pub result: String,
    pub summary: String,
    pub size: String,
    pub elapsed: String,
    pub can_copy: bool,
}

struct Record {
    row: ReceiveLog,
    body: Option<Arc<String>>,
}

#[derive(Default)]
struct View {
    status: String,
    error: String,
    records: VecDeque<Record>,
    sequence: u64,
    jobs: usize,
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
        self.status = "上次接收不确定，可请对方重发".into();
        self.record(started, Err(INTERRUPTED_NOTICE.into()));
    }

    fn record(&mut self, started: Instant, result: Result<Received, String>) {
        let now = chrono::Local::now();
        let action = if result.is_ok() {
            "接收成功"
        } else {
            "接收失败"
        };
        let (body, summary, size) = match result {
            Ok(received) => {
                self.status = format!(
                    "{}  {action}，{} B，已写入剪贴板",
                    now.format("%H:%M:%S"),
                    received.text.len()
                );
                self.error = received.warnings.join("；");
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
                self.error = format!("{action}：{error}");
                if self.records.front().is_some_and(|record| {
                    record.row.result == action && record.row.summary == error
                }) {
                    self.records.pop_front();
                }
                (None, error, String::new())
            }
        };
        self.sequence = self.sequence.wrapping_add(1);
        let elapsed = started.elapsed().as_millis();
        tracing::info!(event = "cross_clipboard_finished", action = "接收", ok = body.is_some(), elapsed_ms = %elapsed, "跨机剪贴板接收结束");
        self.records.push_front(Record {
            row: ReceiveLog {
                id: self.sequence,
                at: now.timestamp_millis(),
                time: now.format("%H:%M:%S").to_string(),
                result: action.into(),
                summary,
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
}

// 仅记录本进程明确未写入、但无法撤销磁盘待接收记录的消息。
type FailedWrites = Mutex<BTreeMap<String, String>>;

type Items = Option<(String, Vec<Item>)>;
enum Event {
    Reload,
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
    pub fn start(path: PathBuf) -> Result<Self, String> {
        Self::start_with(path, |exit| {
            app_exit::listen_module(move |phase| exit.handle(phase))
        })
    }

    fn start_with<L: Send + 'static>(
        path: PathBuf,
        register: impl FnOnce(ExitHandler) -> Result<L, String>,
    ) -> Result<Self, String> {
        let (events, queue) = mpsc::channel();
        let view = Arc::new(Mutex::new(View::default()));
        let closed = Arc::new(Mutex::new(false));
        let worker = Loop {
            events: events.clone(),
            view: Arc::clone(&view),
            closed: Arc::clone(&closed),
            path,
            settings: Settings::default(),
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
        self.events
            .send(Event::Reload)
            .map_err(|_| "剪贴板接收已停止".into())
    }

    pub fn status(&self) -> ReceiveStatus {
        let view = lock(&self.view);
        ReceiveStatus {
            status: view.status.clone(),
            error: view.error.clone(),
            entries: view.records.iter().map(|record| record.row.id).collect(),
        }
    }

    pub fn log(&self, id: u64) -> Option<ReceiveLog> {
        lock(&self.view)
            .records
            .iter()
            .find(|record| record.row.id == id)
            .map(|record| record.row.clone())
    }

    pub fn copy(&self, id: u64) -> Result<(), String> {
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
    settings: Settings,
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
        } else if !view.error.is_empty() {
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
        let _attached = jchtools_foundation::background_runtime::attach(
            jchtools_foundation::tool_catalog::CapabilityKey::CrossClipboardReceive,
        );
        self.refresh();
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
                Ok(Event::Reload) => self.refresh(),
                Ok(Event::Stop) => {
                    self.next = None;
                    self.cancel.store(true, Ordering::Release);
                    self.cancel_delivery();
                }
                Ok(Event::Checked(generation, started, result)) => {
                    lock(&self.view).jobs -= 1;
                    if generation == self.generation && !*lock(&self.closed) {
                        self.reading = false;
                        match result {
                            Ok(Some((oid, items))) => self.deliver(started, oid, items),
                            Err(error) => lock(&self.view).record(started, Err(error)),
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
                            Err(error) => view.record(started, Err(error)),
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.next = Some(Instant::now() + INTERVAL);
                    if !app_exit::paused() && !self.reading && !*lock(&self.closed) {
                        self.check();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn cancel_delivery(&mut self) {
        self.delivery = None;
    }

    fn refresh(&mut self) {
        if *lock(&self.closed) {
            return;
        }
        match Settings::load(&self.path) {
            Ok(setting)
                if setting.repository != self.settings.repository
                    || setting.paused != self.settings.paused =>
            {
                self.settings = setting;
                std::mem::take(&mut self.cancel).store(true, Ordering::Release);
                self.cancel_delivery();
                self.generation = self.generation.wrapping_add(1);
                self.reading = false;
                self.next = (!self.settings.repository.is_empty() && !self.settings.paused)
                    .then(Instant::now);
                let mut view = lock(&self.view);
                view.error.clear();
                if !self.settings.paused && !self.settings.repository.is_empty() {
                    if let Some(oid) = self.interrupted(&self.settings.key()) {
                        view.interrupted(Instant::now(), oid);
                        return;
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
            }
            Err(error) => lock(&self.view).error = error,
            Ok(_) => {}
        }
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
        let cancel = Arc::clone(&self.cancel);
        let active = self
            .delivery
            .as_ref()
            .map(|entry| (entry.oid.clone(), Arc::clone(&entry.cancel)));
        let generation = self.generation;
        self.dispatch(move || {
            let result = check_items(
                active,
                || transport::latest(&repository, &cancel),
                || {
                    transport::receive(
                        &repository,
                        |id| last.as_deref() == Some(id) || interrupted.as_deref() == Some(id),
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
        let closed = Arc::clone(&self.closed);
        let failed_writes = Arc::clone(&self.failed_writes);
        let generation = self.generation;
        self.dispatch(move || {
            let result = deliver(
                &path,
                &repository,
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
    latest: impl FnOnce() -> Result<Option<String>, String>,
    receive: impl FnOnce() -> Result<Items, String>,
) -> Result<Items, String> {
    if let Some((id, cancel_old)) = active {
        if latest()?.as_deref() == Some(&id) {
            return Ok(None);
        }
        cancel_old.store(true, Ordering::Release);
    }
    receive()
}

fn deliver(
    path: &Path,
    repository: &str,
    id: &str,
    items: Vec<Item>,
    cancel: &AtomicBool,
    closed: &Mutex<bool>,
    failed_writes: &FailedWrites,
) -> Result<Receipt, String> {
    let (text, mut warnings) = render(items, cancel)?;
    if text.is_empty() && !warnings.is_empty() {
        return Err(warnings.join("；"));
    }
    let _guard = lock_configuration(path)?;
    let mut current = Settings::load(path)?;
    if current.repository != repository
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

    let previous = current.pending.insert(key.clone(), id.into());
    save_progress(&current, path, id, "prepare")
        .map_err(|error| format!("暂时无法记录待接收消息，保持剪贴板不变，稍后重试：{error}"))?;

    let result = write_clipboard(&text, cancel, closed);
    current.pending.remove(&key);
    lock(failed_writes).remove(&key);
    match result {
        Ok(()) => {
            current.received.insert(key, id.into());
            if let Err(error) = save_progress(&current, path, id, "confirm") {
                warnings.push(format!("已复制，无法保存接收结果；重启后不会自动重试：{error}"));
            }
            Ok(Receipt::Written(Received { text, warnings }))
        }
        Err(error) => {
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
