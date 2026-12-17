//! CC：首帧后装配。界面只处理短文字和摘要，原件读取、Git、转换和剪贴板写入在后台。
mod convert;
mod draft;
use draft::{Draft, EDIT_LIMIT};
#[cfg(test)]
mod tests;
mod transport;
#[cfg(windows)]
mod tray;

use arboard::Clipboard;
use jchtools_ui::{AppWindow, ClipBridge, ClipLogRow};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const LIMIT: usize = 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default, Clone, Serialize, Deserialize)]
struct Settings {
    repository: String,
    paused: bool,
    // 不保存曾使用过的仓库地址，只按其摘要区分接收进度。
    received: BTreeMap<String, String>,
}

impl Settings {
    fn key(&self) -> String {
        blake3::hash(self.repository.as_bytes())
            .to_hex()
            .to_string()
    }

    fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("剪贴板配置无效：{e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("无法读取剪贴板配置：{e}")),
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.persist(path)?;
        Ok(())
    }
}

struct Record {
    row: ClipLogRow,
    body: Option<Arc<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Text(String),
    Image(Vec<u8>),
    File(String, Vec<u8>),
}

struct Receipt {
    summary: String,
    bytes: usize,
    body: Option<String>,
}

impl Receipt {
    fn text(text: String) -> Self {
        let summary = text
            .chars()
            .take(50)
            .collect::<String>()
            .replace(['\r', '\n', '\t'], " ");
        Self {
            summary,
            bytes: text.len(),
            body: Some(text),
        }
    }

    fn sent(items: &[Arc<Item>]) -> Self {
        let bytes = items.iter().map(|item| item.len()).sum();
        if items.iter().all(|item| matches!(**item, Item::Text(_))) {
            let mut body = String::with_capacity(bytes);
            for item in items {
                if let Item::Text(s) = item.as_ref() {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str(s);
                }
            }
            return Self {
                bytes,
                ..Self::text(body)
            };
        }
        Self {
            summary: format!("已发送 {} 项，接收端自动转文字", items.len()),
            bytes,
            body: None,
        }
    }
}

fn write_clipboard(text: &str, cancel: &AtomicBool, closed: &Mutex<bool>) -> Result<(), String> {
    if text.is_empty() || text.contains('\0') {
        return Err("没有可写入的文字或包含空字符，原剪贴板未改动".into());
    }
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        let closed = closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *closed || cancel.load(Ordering::Acquire) {
            return Err("已取消接收".into());
        }
        if let Ok(mut clipboard) = Clipboard::new() {
            if !cancel.load(Ordering::Acquire) && clipboard.set_text(text).is_ok() {
                return Ok(());
            }
        }
    }
    Err("剪贴板被占用，请稍后重试".into())
}

struct Delivery {
    oid: String,
    cancel: Arc<AtomicBool>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

enum Input {
    Paste,
    Files(Vec<PathBuf>),
    Image(arboard::ImageData<'static>),
    Text(String),
}

impl Input {
    fn paste() -> Result<Self, String> {
        let mut clipboard = Clipboard::new().map_err(|_| "剪贴板忙，请稍后重试")?;
        if let Ok(files) = clipboard.get().file_list() {
            if !files.is_empty() {
                return Ok(Self::Files(files));
            }
        }
        if let Ok(text) = clipboard.get_text() {
            return Ok(Self::Text(text));
        }
        clipboard
            .get_image()
            .map(Self::Image)
            .map_err(|_| "请先复制文字、图片或文件".into())
    }
}

pub(super) struct Controller {
    ui: slint::Weak<AppWindow>,
    path: Result<PathBuf, String>,
    settings: RefCell<Settings>,
    records: RefCell<VecDeque<Record>>,
    poll: Timer,
    drop_timer: Timer,
    dropped: RefCell<Vec<PathBuf>>,
    pending: RefCell<VecDeque<Input>>,
    draft: RefCell<Draft>,
    prepare_id: Cell<u64>,
    delivery: RefCell<Option<Delivery>>,
    sending: Cell<bool>,
    receiving: Cell<bool>,
    revision: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    request: RefCell<Arc<AtomicBool>>,
    closed: Arc<Mutex<bool>>,
    workers: Cell<usize>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.cancel.get_mut().store(true, Ordering::Release);
        self.request.get_mut().store(true, Ordering::Release);
    }
}

fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn replace(text: &str, insert: &str, start: i32, end: i32) -> (String, i32) {
    let offset =
        |n| text.floor_char_boundary(usize::try_from(n).unwrap_or_default().min(text.len()));
    let (a, b) = (offset(start.min(end)), offset(start.max(end)));
    let mut result = String::with_capacity(text.len() - (b - a) + insert.len());
    result.push_str(&text[..a]);
    result.push_str(insert);
    let caret = count(result.len());
    result.push_str(&text[b..]);
    (result, caret)
}

fn address(raw: &str) -> Result<&str, String> {
    let url = raw.trim();
    let invalid = "请填写 HTTPS 或 SSH 仓库地址，凭据由系统 Git 管理";
    if url.starts_with('-') || url.chars().any(char::is_control) {
        return Err(invalid.into());
    }
    if url.is_empty() {
        return Ok(url);
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let Some((authority, path)) = rest.split_once('/') else {
            return Err(invalid.into());
        };
        if !matches!(scheme, "https" | "http" | "ssh")
            || authority.is_empty()
            || path.is_empty()
            || authority
                .split_once('@')
                .is_some_and(|(user, _)| scheme != "ssh" || user.contains(':'))
            || rest.contains(['?', '#'])
        {
            return Err(invalid.into());
        }
    } else if !url.split_once(':').is_some_and(|(host, path)| {
        !host.is_empty()
            && !host.contains(['/', '\\', ' '])
            && !path.is_empty()
            && !path.starts_with(':')
    }) {
        return Err(invalid.into());
    }
    Ok(url)
}

impl Controller {
    // 任务只持有弱引用，关窗后不延长服务寿命；空闲时无需消息泵轮询。
    fn background<T: Send + 'static>(
        self: &Rc<Self>,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        complete: impl FnOnce(&Rc<Self>, &AppWindow, Result<T, String>) + 'static,
    ) {
        self.workers.set(self.workers.get() + 1);
        let (tx, rx) = futures_channel::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("cross-clipboard".into())
            .spawn(move || {
                let _ = tx.send(job());
            });
        let weak = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            let result = match worker {
                Ok(_) => rx
                    .await
                    .unwrap_or_else(|_| Err("跨机剪贴板任务意外结束".into())),
                Err(e) => Err(format!("无法启动后台任务：{e}")),
            };
            if let Some(this) = weak.upgrade() {
                this.workers.set(this.workers.get() - 1);
                if let Some(ui) = this.ui.upgrade() {
                    complete(&this, &ui, result);
                }
            }
        });
    }

    fn record(
        &self,
        ui: &AppWindow,
        action: &str,
        started: Instant,
        result: Result<Receipt, String>,
    ) {
        let v = ui.global::<ClipBridge<'_>>();
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        let success = result.is_ok();
        let (title, summary, body, bytes) = match result {
            Ok(receipt) => {
                let title = format!("{action}成功");
                let hint = if action == "接收" {
                    "，已写入剪贴板"
                } else {
                    ""
                };
                v.set_status(format!("{time}  {title}，{} B{hint}", receipt.bytes).into());
                v.set_error(SharedString::default());
                (
                    title,
                    receipt.summary,
                    receipt.body.map(Arc::new),
                    receipt.bytes,
                )
            }
            Err(error) => {
                let title = format!("{action}失败");
                v.set_error(format!("{title}：{error}").into());
                (title, error, None, 0)
            }
        };
        let elapsed = started.elapsed().as_millis();
        tracing::info!(event="cross_clipboard_finished", action, ok=success, bytes, elapsed_ms=?elapsed, "跨机剪贴板操作结束");
        let mut records = self.records.borrow_mut();
        if !success
            && records.front().is_some_and(|r| {
                r.row.result == title.as_str() && r.row.summary == summary.as_str()
            })
        {
            records.pop_front();
        }
        let row = ClipLogRow {
            time: time.into(),
            result: title.into(),
            summary: summary.into(),
            size: if success {
                format!("{bytes} B").into()
            } else {
                SharedString::default()
            },
            elapsed: format!("{elapsed} ms").into(),
            can_copy: body.is_some(),
        };
        records.push_front(Record { row, body });
        records.truncate(10);
        v.set_logs(ModelRc::new(VecModel::from(
            records.iter().map(|r| r.row.clone()).collect::<Vec<_>>(),
        )));
    }

    fn ready(&self, v: &ClipBridge<'_>) {
        let bytes = self.draft.borrow().bytes(v);
        v.set_byte_count(count(bytes));
        v.set_too_large(bytes > LIMIT);
        v.set_can_send(
            !self.sending.get()
                && !v.get_preparing()
                && !v.get_repository().is_empty()
                && bytes <= LIMIT
                && bytes > 0
                && (bytes > v.get_draft().len() || !v.get_draft().trim().is_empty()),
        );
    }

    fn changed(&self, v: &ClipBridge<'_>) {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.ready(v);
    }

    fn set_text(&self, v: &ClipBridge<'_>, text: String, caret: i32) -> i32 {
        let result = if text.len() > EDIT_LIMIT {
            self.draft.borrow_mut().large_text(v, text);
            0
        } else {
            v.set_draft(text.as_str().into());
            caret
        };
        self.changed(v);
        result
    }

    fn configure(self: &Rc<Self>, ui: &AppWindow, next: Settings) {
        if super::exit_paused() {
            return;
        }
        let v = ui.global::<ClipBridge<'_>>();
        let result = self
            .path
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|path| next.save(path).map_err(|e| format!("保存配置失败：{e}")));
        if let Err(e) = result {
            v.set_error(e.into());
            return;
        }
        v.set_error(SharedString::default());
        self.settings.replace(next);
        self.restart(ui);
    }

    fn restart(self: &Rc<Self>, ui: &AppWindow) {
        self.poll.stop();
        self.delivery.take();
        let old = ui.global::<ClipBridge<'_>>().get_repository();
        if old.as_str() != self.settings.borrow().repository {
            self.request
                .replace(Arc::default())
                .store(true, Ordering::Release);
            self.sending.set(false);
            ui.global::<ClipBridge<'_>>().set_can_test(true);
        }
        self.cancel
            .replace(Arc::default())
            .store(true, Ordering::Release);
        self.receiving.set(false);
        let v = ui.global::<ClipBridge<'_>>();
        let settings = self.settings.borrow();
        v.set_repository(settings.repository.as_str().into());
        v.set_paused(settings.paused);
        self.ready(&v);
        if settings.repository.is_empty() {
            v.set_status("未配置仓库".into());
            return;
        }
        if settings.paused {
            v.set_status("已暂停自动接收".into());
            return;
        }
        drop(settings);
        v.set_status("等待新内容".into());
        let weak = Rc::downgrade(self);
        self.poll.start(TimerMode::Repeated, INTERVAL, move || {
            if let Some(this) = weak.upgrade() {
                this.receive();
            }
        });
        self.receive();
    }

    fn receive(self: &Rc<Self>) {
        if super::exit_paused() || self.receiving.replace(true) {
            return;
        }
        let started = Instant::now();
        let settings = self.settings.borrow();
        let repo = settings.repository.clone();
        let last = settings
            .received
            .get(&settings.key())
            .cloned()
            .unwrap_or_default();
        let cancel = self.cancel.borrow().clone();
        let token = cancel.clone();
        let active = self
            .delivery
            .borrow()
            .as_ref()
            .map(|job| (job.oid.clone(), job.cancel.clone()));
        self.background(
            move || {
                if let Some((oid, stale)) = active {
                    if transport::latest(&repo, &cancel)?.as_deref() == Some(&oid) {
                        return Ok(None);
                    }
                    stale.store(true, Ordering::Release);
                }
                transport::receive(&repo, &last, &cancel)
            },
            move |this, ui, result| {
                if token.load(Ordering::Acquire) {
                    return;
                }
                this.receiving.set(false);
                let mut current = this.delivery.borrow_mut();
                if current
                    .as_ref()
                    .is_some_and(|d| d.cancel.load(Ordering::Acquire))
                {
                    current.take();
                    ui.global::<ClipBridge<'_>>()
                        .set_status("等待新内容".into());
                }
                drop(current);
                match result {
                    Ok(Some((oid, items))) => this.deliver(ui, started, oid, items),
                    Err(e) => this.record(ui, "接收", started, Err(e)),
                    Ok(None) => {
                        let v = ui.global::<ClipBridge<'_>>();
                        if v.get_error().starts_with("接收失败：") {
                            v.set_error(SharedString::default());
                        }
                    }
                }
            },
        );
    }

    fn deliver(self: &Rc<Self>, ui: &AppWindow, started: Instant, oid: String, items: Vec<Item>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let closed = self.closed.clone();
        self.delivery.replace(Some(Delivery {
            oid: oid.clone(),
            cancel: cancel.clone(),
        }));
        ui.global::<ClipBridge<'_>>()
            .set_status(format!("正在后台处理 {} 项…", items.len()).into());
        self.background(
            move || {
                let (text, errors) = convert::render(items, &cancel)?;
                if text.is_empty() && !errors.is_empty() {
                    return Err(errors.join("；"));
                }
                write_clipboard(&text, &cancel, &closed)?;
                Ok((Receipt::text(text), errors))
            },
            move |this, ui, result| {
                // 即使关闭已请求取消，仍保存此前已成功写入的当前内容的接收进度。
                if token.load(Ordering::Acquire) {
                    let current = this.delivery.borrow();
                    if result.is_err()
                        || !super::exit_stopping()
                        || !current
                            .as_ref()
                            .is_some_and(|job| Arc::ptr_eq(&job.cancel, &token))
                    {
                        return;
                    }
                }
                this.delivery.take();
                let (receipt, errors) = match result {
                    Ok(value) => value,
                    Err(e) => {
                        this.record(ui, "接收", started, Err(e));
                        return;
                    }
                };
                this.record(ui, "接收", started, Ok(receipt));
                let v = ui.global::<ClipBridge<'_>>();
                if !errors.is_empty() {
                    v.set_error(errors.join("；").into());
                }
                let mut settings = this.settings.borrow_mut();
                let key = settings.key();
                settings.received.insert(key, oid);
                if let Ok(path) = &this.path {
                    if let Err(e) = settings.save(path) {
                        v.set_error(format!("已复制，无法保存接收进度：{e}").into());
                    }
                }
            },
        );
    }

    fn send(self: &Rc<Self>, ui: &AppWindow) {
        let v = ui.global::<ClipBridge<'_>>();
        if super::exit_paused() || !v.get_can_send() {
            return;
        }
        let items = self.draft.borrow().snapshot(&v);
        let revision = self.revision.get();
        let repo = self.settings.borrow().repository.clone();
        let token = self.request.borrow().clone();
        let started = Instant::now();
        self.sending.set(true);
        self.ready(&v);
        v.set_status("正在发送…".into());
        v.set_error(SharedString::default());
        let active = token.clone();
        self.background(
            move || transport::send(&repo, &items, &token).map(|()| Receipt::sent(&items)),
            move |this, ui, result| {
                if active.load(Ordering::Acquire) {
                    return;
                }
                let v = ui.global::<ClipBridge<'_>>();
                this.sending.set(false);
                if result.is_ok() && this.revision.get() == revision {
                    this.draft.borrow_mut().clear(&v);
                }
                this.ready(&v);
                this.record(ui, "发送", started, result);
            },
        );
    }

    pub(super) fn sending(&self) -> bool {
        self.sending.get()
    }

    #[cfg(windows)]
    pub(super) fn active(&self) -> bool {
        self.workers.get() != 0
            || !self.dropped.borrow().is_empty()
            || !self.pending.borrow().is_empty()
    }

    #[cfg(windows)]
    pub(super) fn stop_for_exit(&self) {
        // 等已取得写入许可的系统调用返回；之后任何转换或日志复制都不能再写入。
        *self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.cancel.borrow().store(true, Ordering::Release);
        self.request.borrow().store(true, Ordering::Release);
        if let Some(job) = self.delivery.borrow().as_ref() {
            job.cancel.store(true, Ordering::Release);
        }
        self.drop_timer.stop();
        self.poll.stop();
        self.dropped.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        self.prepare_id.set(self.prepare_id.get().wrapping_add(1));
    }

    #[cfg(windows)]
    pub(super) fn remove_tray(ui: &AppWindow) {
        tray::remove(ui.window());
    }

    pub(super) fn drop_file(self: &Rc<Self>, path: &Path) {
        if super::exit_paused()
            || self
                .ui
                .upgrade()
                .is_none_or(|ui| ui.get_screen() != 12 || ui.get_confirm_kind() != 0)
        {
            return;
        }
        self.dropped.borrow_mut().push(path.to_path_buf());
        let weak = Rc::downgrade(self);
        // Winit 按文件派发，同一次拖放合并成一组标题。
        self.drop_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(80),
            move || {
                if let Some(this) = weak.upgrade() {
                    if let Some(ui) = this.ui.upgrade() {
                        this.enqueue(&ui, Input::Files(this.dropped.take()));
                    }
                }
            },
        );
    }

    fn enqueue(self: &Rc<Self>, ui: &AppWindow, input: Input) {
        self.pending.borrow_mut().push_back(input);
        let v = ui.global::<ClipBridge<'_>>();
        self.revision.set(self.revision.get().wrapping_add(1));
        if !v.get_preparing() {
            self.next(ui);
        }
    }

    fn next(self: &Rc<Self>, ui: &AppWindow) {
        let v = ui.global::<ClipBridge<'_>>();
        let input = self.pending.borrow_mut().pop_front();
        v.set_preparing(input.is_some());
        self.ready(&v);
        let Some(input) = input else {
            return;
        };
        let id = self.prepare_id.get();
        self.background(
            move || input.prepare(),
            move |this, ui, result| {
                if this.prepare_id.get() != id {
                    return;
                }
                let v = ui.global::<ClipBridge<'_>>();
                match result {
                    Ok(mut items) => {
                        v.set_error(SharedString::default());
                        if matches!(items.first(), Some(Item::Text(_))) {
                            if let Some(Item::Text(text)) = items.pop() {
                                if text.len() > EDIT_LIMIT && v.get_draft().is_empty() {
                                    this.set_text(&v, text, 0);
                                } else if text.len() > EDIT_LIMIT {
                                    let (text, _) = replace(
                                        &v.get_draft(),
                                        &text,
                                        v.get_selection_start(),
                                        v.get_selection_end(),
                                    );
                                    this.set_text(&v, text, 0);
                                } else {
                                    v.invoke_insert_text(text.into());
                                }
                            }
                        } else {
                            this.draft.borrow_mut().append(&v, items);
                            this.changed(&v);
                        }
                    }
                    Err(e) => v.set_error(e.into()),
                }
                this.next(ui);
            },
        );
    }
}

pub(super) fn wire(ui: &AppWindow, root: Result<PathBuf, String>) -> Rc<Controller> {
    let v = ui.global::<ClipBridge<'_>>();
    let path = root.map(|dir| dir.join("cross-clipboard.json"));
    let settings = path
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|p| Settings::load(p))
        .unwrap_or_else(|e| {
            v.set_error(e.into());
            Settings::default()
        });
    let controller = Rc::new(Controller {
        ui: ui.as_weak(),
        path,
        settings: RefCell::new(settings),
        records: RefCell::default(),
        poll: Timer::default(),
        drop_timer: Timer::default(),
        dropped: RefCell::default(),
        pending: RefCell::default(),
        draft: RefCell::default(),
        prepare_id: Cell::default(),
        delivery: RefCell::default(),
        sending: Cell::default(),
        receiving: Cell::default(),
        revision: Cell::default(),
        cancel: RefCell::default(),
        request: RefCell::default(),
        closed: Arc::default(),
        workers: Cell::default(),
    });
    // 回调不持有窗口或控制器，事件循环结束时即可取消后台请求。
    let action = || {
        let weak = Rc::downgrade(&controller);
        move || {
            let this = weak.upgrade()?;
            let ui = this.ui.upgrade()?;
            Some((this, ui))
        }
    };
    let get = action();
    v.on_edited(move |text| {
        if let Some((this, ui)) = get() {
            let v = ui.global::<ClipBridge<'_>>();
            if text.len() > EDIT_LIMIT {
                this.set_text(&v, text.to_string(), 0);
            } else {
                this.changed(&v);
            }
        }
    });
    let get = action();
    v.on_replace_selection(move |insert, a, b| {
        let Some((this, ui)) = get() else {
            return 0;
        };
        let v = ui.global::<ClipBridge<'_>>();
        let (text, pos) = replace(&v.get_draft(), &insert, a, b);
        this.set_text(&v, text, pos)
    });
    let get = action();
    v.on_paste(move || {
        if super::exit_paused() {
            return;
        }
        let Some((this, ui)) = get() else {
            return;
        };
        this.enqueue(&ui, Input::Paste);
    });
    let get = action();
    v.on_remove_part(move |index| {
        if let Some((this, ui)) = get() {
            let v = ui.global::<ClipBridge<'_>>();
            this.draft.borrow_mut().remove(&v, index);
            this.changed(&v);
        }
    });
    let get = action();
    v.on_edit_part(move |index| {
        if let Some((this, ui)) = get() {
            let v = ui.global::<ClipBridge<'_>>();
            this.draft.borrow_mut().edit(&v, index);
            this.changed(&v);
        }
    });
    let get = action();
    v.on_clear(move || {
        if let Some((this, ui)) = get() {
            let v = ui.global::<ClipBridge<'_>>();
            this.prepare_id.set(this.prepare_id.get().wrapping_add(1));
            this.drop_timer.stop();
            this.dropped.borrow_mut().clear();
            this.pending.borrow_mut().clear();
            v.set_preparing(false);
            this.draft.borrow_mut().clear(&v);
            this.changed(&v);
        }
    });
    let get = action();
    v.on_send(move || {
        if let Some((this, ui)) = get() {
            this.send(&ui);
        }
    });
    let get = action();
    v.on_copy_log(move |index| {
        if super::exit_paused() {
            return;
        }
        let Some((this, _)) = get() else {
            return;
        };
        let records = this.records.borrow();
        let Some(text) = usize::try_from(index)
            .ok()
            .and_then(|i| records.get(i))
            .and_then(|r| r.body.clone())
        else {
            return;
        };
        drop(records);
        let cancel = this.request.borrow().clone();
        let closed = this.closed.clone();
        this.background(
            move || write_clipboard(&text, &cancel, &closed),
            |_, ui, result| {
                let v = ui.global::<ClipBridge<'_>>();
                match result {
                    Ok(()) => {
                        v.set_status("已复制日志正文".into());
                        v.set_error(SharedString::default());
                    }
                    Err(e) => v.set_error(e.into()),
                }
            },
        );
    });
    let get = action();
    v.on_save_repository(move |raw| {
        let Some((this, ui)) = get() else {
            return;
        };
        let v = ui.global::<ClipBridge<'_>>();
        match address(&raw) {
            Ok(repo) => {
                let mut settings = this.settings.borrow().clone();
                if settings.repository != repo {
                    repo.clone_into(&mut settings.repository);
                    settings.paused = false;
                }
                this.configure(&ui, settings);
            }
            Err(e) => v.set_error(e.into()),
        }
    });
    let get = action();
    v.on_pause_changed(move |paused| {
        if let Some((this, ui)) = get() {
            let mut next = this.settings.borrow().clone();
            next.paused = paused;
            this.configure(&ui, next);
        }
    });
    let get = action();
    v.on_test_connection(move |raw| {
        if super::exit_paused() {
            return;
        }
        let Some((this, ui)) = get() else {
            return;
        };
        let v = ui.global::<ClipBridge<'_>>();
        let repo = match address(&raw) {
            Ok("") => {
                v.set_error("请填写仓库地址".into());
                return;
            }
            Ok(url) => url.to_owned(),
            Err(e) => {
                v.set_error(e.into());
                return;
            }
        };
        v.set_can_test(false);
        v.set_status("正在测试连接…".into());
        let token = this.request.borrow().clone();
        let active = token.clone();
        this.background(
            move || transport::check(&repo, &token),
            move |_, ui, result| {
                if active.load(Ordering::Acquire) {
                    return;
                }
                let v = ui.global::<ClipBridge<'_>>();
                v.set_can_test(true);
                match result {
                    Ok(()) => {
                        v.set_status("连接成功".into());
                        v.set_error(SharedString::default());
                    }
                    Err(e) => {
                        v.set_status("连接失败".into());
                        v.set_error(e.into());
                    }
                }
            },
        );
    });
    #[cfg(windows)]
    {
        let get = action();
        v.on_to_tray(move || {
            if super::exit_paused() {
                return;
            }
            if let Some((_, ui)) = get() {
                if !tray::hide(ui.window()) {
                    ui.global::<ClipBridge<'_>>()
                        .set_error("无法创建托盘图标，请使用普通最小化。".into());
                }
            }
        });
    }
    controller.restart(ui);
    controller
}
