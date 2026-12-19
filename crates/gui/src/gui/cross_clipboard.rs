//! CC：首帧后装配。界面只处理短文字和摘要，原件读取、Git、转换和剪贴板写入在后台。
mod draft;
use draft::{Draft, EDIT_LIMIT};
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod tray;

use arboard::Clipboard;
#[cfg(test)]
use jchtools_cross_clipboard as convert;
use jchtools_cross_clipboard::{self as transport, write_clipboard, Item, Settings, LIMIT};
#[cfg(windows)]
use jchtools_cross_clipboard::{ReceiveLog, ReceiveStatus};
use jchtools_ui::{AppWindow, ClipBridge, ClipLogRow};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
struct Record {
    at: i64,
    #[cfg(windows)]
    remote: Option<u64>,
    row: ClipLogRow,
    body: Option<Arc<String>>,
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
    #[cfg(windows)]
    received: RefCell<Vec<Record>>,
    #[cfg(windows)]
    last_remote: RefCell<ReceiveStatus>,
    poll: Timer,
    drop_timer: Timer,
    dropped: RefCell<Vec<PathBuf>>,
    pending: RefCell<VecDeque<Input>>,
    draft: RefCell<Draft>,
    prepare_id: Cell<u64>,
    sending: Cell<bool>,
    #[cfg(windows)]
    receiving: Cell<bool>,
    #[cfg(windows)]
    receiver_attached: Cell<bool>,
    #[cfg(windows)]
    receiver_generation: Cell<u64>,
    revision: Cell<u64>,
    request: RefCell<Arc<AtomicBool>>,
    closed: Arc<Mutex<bool>>,
    workers: Cell<usize>,
}

impl Drop for Controller {
    fn drop(&mut self) {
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
        let now = chrono::Local::now();
        let time = now.format("%H:%M:%S").to_string();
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
        records.push_front(Record {
            at: now.timestamp_millis(),
            #[cfg(windows)]
            remote: None,
            row,
            body,
        });
        records.truncate(10);
        drop(records);
        self.publish_logs(&v);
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
            .and_then(|path| next.save_configuration(path));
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
        let old = ui.global::<ClipBridge<'_>>().get_repository();
        if old.as_str() != self.settings.borrow().repository {
            self.request
                .replace(Arc::default())
                .store(true, Ordering::Release);
            self.sending.set(false);
            ui.global::<ClipBridge<'_>>().set_can_test(true);
        }
        let v = ui.global::<ClipBridge<'_>>();
        let settings = self.settings.borrow();
        v.set_repository(settings.repository.as_str().into());
        v.set_paused(settings.paused);
        self.ready(&v);
        let status = if settings.repository.is_empty() {
            "未配置仓库"
        } else if settings.paused {
            "已暂停自动接收"
        } else {
            "等待新内容"
        };
        v.set_status(status.into());
        drop(settings);
        #[cfg(windows)]
        self.observe_receiver();
    }

    fn entries(&self) -> Vec<Record> {
        let mut records: Vec<_> = self.records.borrow().iter().cloned().collect();
        #[cfg(windows)]
        records.extend(self.received.borrow().iter().cloned());
        records.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        records.truncate(10);
        records
    }

    fn publish_logs(&self, view: &ClipBridge<'_>) {
        view.set_logs(ModelRc::new(VecModel::from(
            self.entries()
                .into_iter()
                .map(|entry| entry.row)
                .collect::<Vec<_>>(),
        )));
    }

    #[cfg(windows)]
    fn observe_receiver(self: &Rc<Self>) {
        if cfg!(test) {
            return;
        }
        self.receiver_attached.set(false);
        self.receiver_generation
            .set(self.receiver_generation.get().wrapping_add(1));
        let weak = Rc::downgrade(self);
        self.poll
            .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                if let Some(this) = weak.upgrade() {
                    let reload = !this.receiver_attached.get();
                    if reload
                        || this
                            .ui
                            .upgrade()
                            .is_some_and(|ui| ui.get_active_tool_id() == "cross-clipboard")
                    {
                        this.poll_receiver(reload);
                    }
                }
            });
        self.poll_receiver(true);
    }

    #[cfg(windows)]
    fn poll_receiver(self: &Rc<Self>, reload: bool) {
        use jchtools_foundation::app_exit::ControlEndpoint::Background;
        if super::exit_paused() || self.receiving.get() {
            return;
        }
        self.receiving.set(true);
        let generation = self.receiver_generation.get();
        let existing = self.last_remote.borrow().entries.clone();
        self.background(
            move || {
                if reload {
                    Background.activate("clipboard")?;
                }
                let status: ReceiveStatus =
                    serde_json::from_str(&Background.request("clipboard:status")?)
                        .map_err(|error| error.to_string())?;
                let rows = status
                    .entries
                    .iter()
                    .filter(|id| !existing.contains(id))
                    .filter_map(|id| {
                        Background
                            .request(&format!("clipboard:log:{id}"))
                            .ok()
                            .and_then(|row| serde_json::from_str::<ReceiveLog>(&row).ok())
                    })
                    .collect::<Vec<_>>();
                Ok((status, rows))
            },
            move |this, ui, result| {
                this.receiving.set(false);
                if generation != this.receiver_generation.get() {
                    this.poll_receiver(true);
                    return;
                }
                let v = ui.global::<ClipBridge<'_>>();
                let (status, rows) = match result {
                    Ok(result) => result,
                    Err(error) => {
                        if reload && !this.settings.borrow().repository.is_empty() {
                            v.set_error(error.into());
                        }
                        return;
                    }
                };
                if reload {
                    this.receiver_attached.set(true);
                }
                let mut known = this.received.borrow_mut();
                known.retain(|entry| entry.remote.is_some_and(|id| status.entries.contains(&id)));
                for row in rows {
                    if known.iter().any(|entry| entry.remote == Some(row.id)) {
                        continue;
                    }
                    known.push(Record {
                        at: row.at,
                        remote: Some(row.id),
                        body: None,
                        row: ClipLogRow {
                            time: row.time.into(),
                            result: row.result.into(),
                            summary: row.summary.into(),
                            size: row.size.into(),
                            elapsed: row.elapsed.into(),
                            can_copy: row.can_copy,
                        },
                    });
                }
                let mut previous = this.last_remote.borrow_mut();
                if status.status != previous.status && !status.status.is_empty() {
                    v.set_status(status.status.as_str().into());
                }
                if status.error != previous.error
                    && (!status.error.is_empty() || v.get_error().as_str() == previous.error)
                {
                    v.set_error(status.error.as_str().into());
                }
                *previous = status;
                previous.entries = known.iter().filter_map(|entry| entry.remote).collect();
                drop(known);
                this.publish_logs(&v);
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
        self.request.borrow().store(true, Ordering::Release);
        self.drop_timer.stop();
        self.poll.stop();
        self.dropped.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        self.prepare_id.set(self.prepare_id.get().wrapping_add(1));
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
        #[cfg(windows)]
        received: RefCell::default(),
        #[cfg(windows)]
        last_remote: RefCell::default(),
        poll: Timer::default(),
        drop_timer: Timer::default(),
        dropped: RefCell::default(),
        pending: RefCell::default(),
        draft: RefCell::default(),
        prepare_id: Cell::default(),
        sending: Cell::default(),
        #[cfg(windows)]
        receiving: Cell::default(),
        #[cfg(windows)]
        receiver_attached: Cell::default(),
        #[cfg(windows)]
        receiver_generation: Cell::default(),
        revision: Cell::default(),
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
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| this.entries().get(i).cloned())
        else {
            return;
        };
        let cancel = this.request.borrow().clone();
        let closed = this.closed.clone();
        this.background(
            move || {
                #[cfg(windows)]
                if let Some(id) = entry.remote {
                    return jchtools_foundation::app_exit::ControlEndpoint::Background
                        .request(&format!("clipboard:copy:{id}"))
                        .map(|_| ());
                }
                let text = entry.body.ok_or("日志正文不再可用")?;
                write_clipboard(&text, &cancel, &closed)
            },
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
                        .set_error("无法隐藏主窗口，请使用普通最小化。".into());
                }
            }
        });
    }
    controller.restart(ui);
    controller
}

#[cfg(windows)]
pub(super) fn restore_hidden_window(ui: &AppWindow) {
    let _ = tray::restore(ui.window());
}
