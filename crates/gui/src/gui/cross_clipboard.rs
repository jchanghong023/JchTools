//! CC：首帧后装配。界面只处理短文字和摘要，原件读取、Git、转换和剪贴板写入在后台。
use jchtools_ui::PageKey;

mod draft;
mod runtime;
use draft::{Draft, DraftView, EDIT_LIMIT};
use runtime::{Backend, ClipboardView, Runtime, SlintRuntime, Slot, Window};
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod tray;

use arboard::Clipboard;
use jchtools_cross_clipboard::{self as transport, Item, Settings, LIMIT};
#[cfg(windows)]
use jchtools_cross_clipboard::{ReceiveLog, ReceiveStatus};
use jchtools_ui::{AppWindow, ClipBridge, ClipLogRow};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use std::{
    cell::{Cell, OnceCell, RefCell},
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
    remote: Option<String>,
    row: ClipLogRow,
    body: Option<Arc<String>>,
}

fn push_record(
    records: &mut VecDeque<Record>,
    action: &str,
    at: i64,
    time: &str,
    elapsed: u128,
    result: Result<Receipt, String>,
) -> Result<String, String> {
    let success = result.is_ok();
    let (title, summary, body, bytes, feedback) = match result {
        Ok(receipt) => {
            let title = format!("{action}成功");
            let hint = if action == "接收" {
                "，已写入剪贴板"
            } else {
                ""
            };
            let status = format!("{time}  {title}，{} B{hint}", receipt.bytes);
            (
                title,
                receipt.summary,
                receipt.body.map(Arc::new),
                receipt.bytes,
                Ok(status),
            )
        }
        Err(error) => {
            let title = if error.starts_with(transport::SEND_UNCONFIRMED) {
                "发送结果未确认".to_owned()
            } else {
                format!("{action}失败")
            };
            let feedback = Err(format!("{title}：{error}"));
            (title, error, None, 0, feedback)
        }
    };
    tracing::info!(event="cross_clipboard_finished", action, ok=success, bytes, elapsed_ms=?elapsed, "跨机剪贴板操作结束");
    if !success
        && records
            .front()
            .is_some_and(|r| r.row.result == title.as_str() && r.row.summary == summary.as_str())
    {
        records.pop_front();
    }
    records.push_front(Record {
        at,
        #[cfg(windows)]
        remote: None,
        row: ClipLogRow {
            time: time.into(),
            result: title.into(),
            summary: summary.into(),
            details: SharedString::default(),
            size: if success {
                format!("{bytes} B").into()
            } else {
                SharedString::default()
            },
            elapsed: format!("{elapsed} ms").into(),
            can_copy: body.is_some(),
        },
        body,
    });
    records.truncate(10);
    feedback
}

fn latest_records<'a>(entries: impl Iterator<Item = &'a Record>) -> Vec<Record> {
    let mut records: Vec<_> = entries.cloned().collect();
    records.sort_by_key(|entry| std::cmp::Reverse(entry.at));
    records.truncate(10);
    records
}

#[cfg(windows)]
fn receive_row(
    id: &str,
    request: &impl Fn(&str) -> Result<String, String>,
) -> Result<ReceiveLog, String> {
    let mut json = request(&format!("clipboard:log:{id}"))?;
    if json.starts_with('+') {
        json.remove(0);
        while !json.is_empty() {
            let chunk = request(&format!("clipboard:log:{id}@{}", json.len()))?;
            if let Some(last) = chunk.strip_prefix('=') {
                json.push_str(last);
                break;
            }
            let part = chunk
                .strip_prefix('+')
                .filter(|part| !part.is_empty())
                .ok_or("日志分块无效")?;
            json.push_str(part);
        }
    }
    let row: ReceiveLog = serde_json::from_str(&json).map_err(|_| "日志内容无效")?;
    if row.id != id {
        return Err("日志编号不一致".into());
    }
    Ok(row)
}

#[cfg(windows)]
fn receive_logs(
    existing: &[String],
    request: impl Fn(&str) -> Result<String, String>,
) -> Result<(ReceiveStatus, Vec<ReceiveLog>), String> {
    let status: ReceiveStatus =
        serde_json::from_str(&request("clipboard:status")?).map_err(|error| error.to_string())?;
    let rows = status
        .entries
        .iter()
        .filter(|id| !existing.contains(id))
        .filter_map(|id| {
            receive_row(id, &request).inspect_err(|error| {
                tracing::warn!(event = "cross_clipboard_log_failed", %id, %error, "接收日志读取失败，下次刷新重试");
            }).ok()
        })
        .collect();
    Ok((status, rows))
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
struct RemoteUpdate<'a> {
    status: Option<&'a str>,
    error: Option<&'a str>,
    history_changed: bool,
}

#[cfg(windows)]
fn reconcile_remote<'a>(
    known: &mut Vec<Record>,
    previous: &'a mut ReceiveStatus,
    mut status: ReceiveStatus,
    rows: Vec<ReceiveLog>,
    displayed_error: &str,
) -> RemoteUpdate<'a> {
    let count = known.len();
    known.retain(|entry| entry.remote.as_ref().is_some_and(|id| status.entries.contains(id)));
    let mut history_changed = known.len() != count;
    for row in rows {
        if !status.entries.contains(&row.id)
            || known.iter().any(|entry| entry.remote.as_ref() == Some(&row.id))
        {
            continue;
        }
        history_changed = true;
        known.push(Record {
            at: row.at,
            remote: Some(row.id),
            body: None,
            row: ClipLogRow {
                time: row.time.into(),
                result: row.result.into(),
                summary: row.summary.into(),
                details: row.details.join("\n").into(),
                size: row.size.into(),
                elapsed: row.elapsed.into(),
                can_copy: row.can_copy,
            },
        });
    }
    let status_changed = status.status != previous.status && !status.status.is_empty();
    let error_changed = status.error != previous.error
        && (!status.error.is_empty() || displayed_error == previous.error);
    if history_changed {
        status.entries.clear();
        status
            .entries
            .extend(known.iter().filter_map(|entry| entry.remote.clone()));
    } else {
        std::mem::swap(&mut status.entries, &mut previous.entries);
    }
    *previous = status;
    RemoteUpdate {
        status: status_changed.then_some(previous.status.as_str()),
        error: error_changed.then_some(previous.error.as_str()),
        history_changed,
    }
}

struct SendTicket {
    revision: u64,
    active: Arc<AtomicBool>,
}

impl SendTicket {
    fn finish(
        &self,
        current_revision: u64,
        sending: &Cell<bool>,
        result: &Result<Receipt, String>,
        clear: impl FnOnce(),
    ) -> bool {
        if self.active.load(Ordering::Acquire) {
            return false;
        }
        sending.set(false);
        if result.is_ok() && self.revision == current_revision {
            clear();
        }
        true
    }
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

pub(super) enum Input {
    Files(Vec<PathBuf>),
    Image(arboard::ImageData<'static>),
    Text(String),
}

impl Input {
    fn paste() -> Result<Self, String> {
        Self::resolve_paste(
            Clipboard::new(),
            |clipboard| clipboard.get().file_list().ok(),
            |clipboard| clipboard.get_text().ok(),
            |clipboard| clipboard.get_image().ok(),
        )
    }

    fn resolve_paste<C, E>(
        clipboard: Result<C, E>,
        files: impl FnOnce(&mut C) -> Option<Vec<PathBuf>>,
        text: impl FnOnce(&mut C) -> Option<String>,
        image: impl FnOnce(&mut C) -> Option<arboard::ImageData<'static>>,
    ) -> Result<Self, String> {
        let mut clipboard = clipboard.map_err(|_| "剪贴板忙，请稍后重试")?;
        if let Some(files) = files(&mut clipboard).filter(|files| !files.is_empty()) {
            return Ok(Self::Files(files));
        }
        if let Some(text) = text(&mut clipboard) {
            return Ok(Self::Text(text));
        }
        image(&mut clipboard)
            .map(Self::Image)
            .ok_or_else(|| "请先复制文字、图片或文件".into())
    }
}

enum PendingInput {
    Drop,
    Ready(Result<Input, String>),
}

#[derive(Default)]
struct Incoming {
    dropped: Vec<PathBuf>,
    pending: VecDeque<PendingInput>,
    working: bool,
    generation: u64,
}

impl Incoming {
    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.dropped.clear();
        self.pending.clear();
        self.working = false;
    }

    fn drop_file(&mut self, path: &Path) -> bool {
        let first = self.dropped.is_empty();
        if first {
            self.pending.push_back(PendingInput::Drop);
        }
        self.dropped.push(path.to_path_buf());
        first
    }

    fn finish_drop(&mut self) {
        if let Some(slot) = self.pending.iter_mut().find(|slot| matches!(slot, PendingInput::Drop)) {
            *slot = PendingInput::Ready(Ok(Input::Files(std::mem::take(&mut self.dropped))));
        }
    }

    fn next(&mut self) -> Option<(u64, Result<Input, String>)> {
        if self.working || !matches!(self.pending.front(), Some(PendingInput::Ready(_))) {
            return None;
        }
        let Some(PendingInput::Ready(input)) = self.pending.pop_front() else {
            unreachable!("仅就绪的输入可以出队");
        };
        self.working = true;
        Some((self.generation, input))
    }

    fn accepts(&self, generation: u64) -> bool {
        self.generation == generation
    }

    fn busy(&self) -> bool {
        self.working || !self.pending.is_empty()
    }
}

pub(super) type Controller = ClipboardController<SlintRuntime>;

pub(super) struct ClipboardController<R> {
    runtime: R,
    path: OnceCell<Result<PathBuf, String>>,
    restore_error: RefCell<Option<String>>,
    settings: RefCell<Settings>,
    records: RefCell<VecDeque<Record>>,
    #[cfg(windows)]
    received: RefCell<Vec<Record>>,
    #[cfg(windows)]
    last_remote: RefCell<ReceiveStatus>,
    incoming: RefCell<Incoming>,
    draft: RefCell<Draft>,
    sending: Cell<bool>,
    #[cfg(windows)]
    receiving: Cell<bool>,
    #[cfg(windows)]
    observing: Cell<bool>,
    #[cfg(windows)]
    hiding: Cell<bool>,
    #[cfg(windows)]
    receiver_generation: Cell<u64>,
    #[cfg(windows)]
    configuration_generation: Cell<u64>,
    revision: Cell<u64>,
    request: RefCell<Arc<AtomicBool>>,
    closed: Arc<Mutex<bool>>,
    workers: Cell<usize>,
}

impl<R> Drop for ClipboardController<R> {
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

fn repository_settings(settings: &Settings, raw: &str) -> Result<Settings, String> {
    let repo = address(raw)?;
    let mut next = settings.clone();
    if next.repository != repo {
        repo.clone_into(&mut next.repository);
        next.paused = false;
    }
    Ok(next)
}

fn save_configuration(path: &Result<PathBuf, String>, next: Settings) -> Result<Settings, String> {
    let path = path.as_ref().map_err(Clone::clone)?;
    let started = Instant::now();
    tracing::info!(event = "cross_clipboard_save", path = %path.display(),
        configured = !next.repository.is_empty(), paused = next.paused, "开始保存跨机剪贴板配置");
    next.save_configuration(path).inspect_err(|error| {
        tracing::warn!(event = "cross_clipboard_save_failed", path = %path.display(),
            elapsed_ms = %started.elapsed().as_millis(), %error, "保存失败，保留当前配置");
    })?;
    tracing::info!(event = "cross_clipboard_saved", path = %path.display(),
        elapsed_ms = %started.elapsed().as_millis(), "跨机剪贴板配置已保存");
    Ok(next)
}

fn test_repository(raw: &str) -> Result<&str, String> {
    let repo = address(raw)?;
    if repo.is_empty() {
        return Err("请填写仓库地址".into());
    }
    Ok(repo)
}

fn receiver_label(settings: &Settings) -> &'static str {
    if settings.repository.is_empty() {
        "未配置仓库"
    } else if settings.paused {
        "已暂停自动接收"
    } else {
        "等待新内容"
    }
}

fn request_token(repository_changed: bool, request: &RefCell<Arc<AtomicBool>>) {
    if repository_changed {
        request
            .replace(Arc::default())
            .store(true, Ordering::Release);
    }
}

fn copy_record(
    entry: Record,
    #[cfg(windows)] request: impl FnOnce(&str) -> Result<String, String>,
    write: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    #[cfg(windows)]
    if let Some(id) = entry.remote {
        return request(&format!("clipboard:copy:{id}")).map(|_| ());
    }
    let text = entry.body.ok_or("日志正文不再可用")?;
    write(&text)
}

fn configuration(
    root: Result<PathBuf, String>,
) -> (Result<PathBuf, String>, Result<Settings, String>) {
    let path = root.and_then(|dir| jchtools_cross_clipboard::settings_path(&dir));
    let settings = path
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|path| Settings::load(path));
    (path, settings)
}

impl<R: Runtime> ClipboardController<R> {
    fn new(runtime: R) -> Rc<Self> {
        Rc::new(Self {
            runtime,
            path: OnceCell::new(),
            restore_error: RefCell::default(),
            settings: RefCell::new(Settings::default()),
            records: RefCell::default(),
            #[cfg(windows)]
            received: RefCell::default(),
            #[cfg(windows)]
            last_remote: RefCell::default(),
            incoming: RefCell::default(),
            draft: RefCell::default(),
            sending: Cell::default(),
            #[cfg(windows)]
            receiving: Cell::default(),
            #[cfg(windows)]
            observing: Cell::default(),
            #[cfg(windows)]
            hiding: Cell::default(),
            #[cfg(windows)]
            receiver_generation: Cell::default(),
            #[cfg(windows)]
            configuration_generation: Cell::default(),
            revision: Cell::default(),
            request: RefCell::default(),
            closed: Arc::default(),
            workers: Cell::default(),
        })
    }

    fn restore_configuration(self: &Rc<Self>, root: Result<PathBuf, String>) {
        let weak = Rc::downgrade(self);
        self.runtime.background(
            move || Ok(configuration(root)),
            move |result| {
                let Some(this) = weak.upgrade() else { return };
                let Some(ui) = this.runtime.ui() else { return };
                let (path, settings) = result.unwrap_or_else(|error| (Err(error.clone()), Err(error)));
                let _ = this.path.set(path);
                this.loaded_configuration(&ui, settings);
                #[cfg(windows)]
                this.observation_changed();
            },
        );
    }

    fn loaded_configuration(self: &Rc<Self>, ui: &R::Ui, result: Result<Settings, String>) {
        let view = ui.clip();
        let previous = self.restore_error.take();
        let owns_error = previous
            .as_deref()
            .is_none_or(|old| old == view.get_error().as_str());
        match result {
            Ok(settings) => {
                if previous.is_some() {
                    tracing::info!(
                        event = "cross_clipboard_restore_recovered",
                        "前台读取剪贴板配置已恢复"
                    );
                    if owns_error {
                        view.set_error(SharedString::default());
                    }
                }
                if view.get_address().is_empty() {
                    view.set_address(settings.repository.as_str().into());
                }
                self.settings.replace(settings);
            }
            Err(error) => {
                if owns_error {
                    view.set_error(error.as_str().into());
                }
                if let Some(Ok(path)) = self.path.get() {
                    tracing::warn!(event = "cross_clipboard_restore_failed", path = %path.display(),
                        %error, "读取剪贴板配置失败，五秒后重试");
                    let _ = self.restore_error.replace(Some(error));
                    self.retry_restore();
                }
            }
        }
        self.refresh_view(ui);
    }

    fn retry_restore(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.runtime.start(
            Slot::Restore,
            TimerMode::SingleShot,
            Duration::from_secs(5),
            move || {
                let Some(this) = weak.upgrade() else { return };
                if this.runtime.exit_paused() {
                    this.retry_restore();
                    return;
                }
                let Some(Ok(load_path)) = this.path.get().cloned() else {
                    return;
                };
                let weak = Rc::downgrade(&this);
                this.runtime.background(
                    move || Settings::load(&load_path),
                    move |result| {
                        let Some(this) = weak.upgrade() else { return };
                        let Some(ui) = this.runtime.ui() else { return };
                        // 明确保存优先于启动恢复，迟到的旧配置不得回填。
                        if this.restore_error.borrow().is_none() {
                            return;
                        }
                        if !ui.clip().get_can_configure() {
                            this.retry_restore();
                            return;
                        }
                        this.loaded_configuration(&ui, result);
                    },
                );
            },
        );
    }

    // 任务只持有弱引用，关窗后不延长服务寿命；空闲时无需消息泵轮询。
    fn background<T: Send + 'static>(
        self: &Rc<Self>,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        complete: impl FnOnce(&Rc<Self>, &R::Ui, Result<T, String>) + 'static,
    ) {
        self.workers.set(self.workers.get() + 1);
        let weak = Rc::downgrade(self);
        self.runtime.background(job, move |result| {
            if let Some(this) = weak.upgrade() {
                this.workers.set(this.workers.get() - 1);
                if let Some(ui) = this.runtime.ui() {
                    complete(&this, &ui, result);
                }
            }
        });
    }

    fn record(&self, ui: &R::Ui, action: &str, started: Instant, result: Result<Receipt, String>) {
        let v = ui.clip();
        let (now, elapsed) = self.runtime.receipt_time(started);
        let time = now.format("%H:%M:%S").to_string();
        let feedback = push_record(
            &mut self.records.borrow_mut(),
            action,
            now.timestamp_millis(),
            &time,
            elapsed.as_millis(),
            result,
        );
        match feedback {
            Ok(status) => {
                v.set_status(status.into());
                v.set_error(SharedString::default());
            }
            Err(error) => {
                v.set_status(
                    if error.starts_with("发送结果未确认") {
                        "发送结果未确认"
                    } else {
                        "发送失败"
                    }
                    .into(),
                );
                v.set_error(error.into());
            }
        }
        self.publish_logs(&v);
    }

    fn ready(&self, v: &impl ClipboardView) {
        let (bytes, can_send) = self.draft.borrow().availability(
            v,
            !v.get_repository().is_empty(),
            self.incoming.borrow().busy(),
            self.sending.get() || !v.get_can_configure(),
        );
        v.set_byte_count(count(bytes));
        v.set_too_large(bytes > LIMIT);
        v.set_can_send(can_send);
    }

    fn changed(&self, v: &impl ClipboardView) {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.ready(v);
    }

    fn set_text(&self, v: &impl ClipboardView, text: String, caret: i32) -> i32 {
        let result = self.draft.borrow_mut().set_text(v, text, caret);
        self.changed(v);
        result
    }

    fn configure(self: &Rc<Self>, ui: &R::Ui, next: Settings, update_address: bool) {
        let v = ui.clip();
        if self.runtime.exit_paused() || !v.get_can_configure() {
            return;
        }
        let Some(path) = self.path.get().cloned() else {
            v.set_error("正在恢复仓库配置，请稍后重试。".into());
            return;
        };
        v.set_can_configure(false);
        self.ready(&v);
        self.background(
            move || save_configuration(&path, next),
            move |this, ui, result| {
                let view = ui.clip();
                view.set_can_configure(true);
                match result {
                    Ok(settings) => {
                        if update_address {
                            view.set_address(settings.repository.as_str().into());
                        }
                        this.runtime.stop(Slot::Restore);
                        let _ = this.restore_error.take();
                        this.settings.replace(settings);
                        view.set_error(SharedString::default());
                        this.refresh_view(ui);
                        #[cfg(windows)]
                        this.apply_configuration();
                    }
                    Err(error) => {
                        #[cfg(windows)]
                        super::app_exit::withdraw_window_close("跨机剪贴板配置保存失败，请检查后重试。");
                        view.set_error(error.into());
                        this.ready(&view);
                    }
                }
            },
        );
    }

    fn refresh_view(&self, ui: &R::Ui) {
        let v = ui.clip();
        let old = v.get_repository();
        let repository_changed = old.as_str() != self.settings.borrow().repository;
        request_token(repository_changed, &self.request);
        if repository_changed {
            self.sending.set(false);
            v.set_can_test(true);
            v.set_test_feedback(SharedString::default());
        }
        let settings = self.settings.borrow();
        v.set_repository(settings.repository.as_str().into());
        v.set_paused(settings.paused);
        self.ready(&v);
        v.set_status(receiver_label(&settings).into());
    }

    fn entries(&self) -> Vec<Record> {
        let local = self.records.borrow();
        #[cfg(windows)]
        let received = self.received.borrow();
        #[cfg(windows)]
        let entries = local.iter().chain(received.iter());
        #[cfg(not(windows))]
        let entries = local.iter();
        latest_records(entries)
    }

    fn publish_logs(&self, view: &impl ClipboardView) {
        view.set_logs(self.entries().into_iter().map(|entry| entry.row).collect());
    }

    #[cfg(windows)]
    fn apply_configuration(self: &Rc<Self>) {
        // 配置回执属于保存任务，不因切页或关窗停止观察而失效。
        let generation = self.bump_observation();
        self.configuration_generation.set(generation);
        let io = self.runtime.io();
        self.background(
            move || io.activate_receiver(),
            move |this, ui, result| {
                if generation != this.configuration_generation.get() {
                    return;
                }
                match result {
                    Ok(_) => {
                        tracing::info!(event = "cross_clipboard_applied", "后台已确认应用剪贴板配置");
                        this.poll_receiver();
                    }
                    Err(error) => {
                        tracing::warn!(event = "cross_clipboard_apply_failed", %error, "后台未确认应用剪贴板配置");
                        ui.clip().set_error(format!("配置已保存，未确认后台已应用：{error}，请重新保存。").into());
                        super::app_exit::withdraw_window_close("跨机剪贴板配置已保存，但后台未确认应用，请重新保存。");
                    }
                }
            },
        );
    }

    #[cfg(windows)]
    fn bump_observation(&self) -> u64 {
        let next = self.receiver_generation.get().wrapping_add(1);
        self.receiver_generation.set(next);
        next
    }

    #[cfg(windows)]
    pub(super) fn observation_changed(self: &Rc<Self>) {
        let visible = self.path.get().is_some() && self.runtime.ui().is_some_and(|ui| {
            ui.screen() == PageKey::CrossClipboard && self.runtime.visible(&ui)
        });
        if self.observing.replace(visible) == visible {
            return;
        }
        self.bump_observation();
        if !visible {
            self.runtime.stop(Slot::Receive);
            return;
        }
        let weak = Rc::downgrade(self);
        self.runtime.start(
            Slot::Receive,
            TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                if let Some(this) = weak.upgrade() {
                    this.observation_changed();
                    this.poll_receiver();
                }
            },
        );
        self.poll_receiver();
    }

    #[cfg(windows)]
    fn poll_receiver(self: &Rc<Self>) {
        if !self.observing.get() || self.runtime.exit_paused() || self.receiving.get() {
            return;
        }
        self.receiving.set(true);
        let generation = self.receiver_generation.get();
        let existing = self.last_remote.borrow().entries.clone();
        let io = self.runtime.io();
        let weak = Rc::downgrade(self);
        // 只观察统一后台接收状态，不是前台收件或需要退出等待的工作。
        self.runtime.background(
            move || receive_logs(&existing, |command| io.request_receiver(command)),
            move |result| {
                let Some(this) = weak.upgrade() else { return };
                this.receiving.set(false);
                let Some(ui) = this.runtime.ui() else { return };
                if generation != this.receiver_generation.get() {
                    this.poll_receiver();
                    return;
                }
                this.observation_changed();
                if !this.observing.get() {
                    return;
                }
                let v = ui.clip();
                let Ok((status, rows)) = result else { return };
                let mut previous = this.last_remote.borrow_mut();
                let RemoteUpdate {
                    status,
                    error,
                    history_changed,
                } = reconcile_remote(
                    &mut this.received.borrow_mut(),
                    &mut previous,
                    status,
                    rows,
                    &v.get_error(),
                );
                if let Some(status) = status {
                    v.set_status(status.into());
                }
                if let Some(error) = error {
                    v.set_error(error.into());
                }
                drop(previous);
                if history_changed {
                    this.publish_logs(&v);
                }
            },
        );
    }

    fn send(self: &Rc<Self>, ui: &R::Ui) {
        let v = ui.clip();
        if self.runtime.exit_paused() || !v.get_can_send() {
            return;
        }
        let items = self.draft.borrow().snapshot(&v);
        let repo = self.settings.borrow().repository.clone();
        let token = self.request.borrow().clone();
        let ticket = SendTicket {
            revision: self.revision.get(),
            active: token.clone(),
        };
        let started = Instant::now();
        self.sending.set(true);
        self.ready(&v);
        v.set_status("正在发送…".into());
        v.set_error(SharedString::default());
        let io = self.runtime.io();
        self.background(
            move || {
                io.send(&repo, &items, &token)
                    .map(|()| Receipt::sent(&items))
            },
            move |this, ui, result| {
                let v = ui.clip();
                if ticket.finish(this.revision.get(), &this.sending, &result, || {
                    this.draft.borrow_mut().clear(&v);
                }) {
                    this.ready(&v);
                    this.record(ui, "发送", started, result);
                }
            },
        );
    }

    #[cfg(test)]
    pub(super) fn sending(&self) -> bool {
        self.sending.get()
    }

    #[cfg(windows)]
    pub(super) fn active(&self) -> bool {
        self.workers.get() != 0 || self.incoming.borrow().busy()
    }

    #[cfg(windows)]
    pub(super) fn stop_for_exit(&self) {
        // 等已取得写入许可的系统调用返回；之后任何转换或日志复制都不能再写入。
        *self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.request.borrow().store(true, Ordering::Release);
        self.runtime.stop(Slot::Drop);
        self.runtime.stop(Slot::Receive);
        self.runtime.stop(Slot::Restore);
        self.observing.set(false);
        self.bump_observation();
        self.incoming.borrow_mut().cancel();
    }

    #[cfg(windows)]
    pub(super) fn resume_after_close(self: &Rc<Self>) {
        let Some(ui) = self.runtime.ui() else { return };
        // 旧请求始终持有已取消的令牌，重新开放写入只对新请求有效。
        request_token(true, &self.request);
        *self.closed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        let view = ui.clip();
        view.set_preparing(false);
        if !view.get_can_test() {
            view.set_can_test(true);
            view.set_test_feedback(SharedString::default());
        }
        if self.sending.replace(false) {
            view.set_status("发送已取消，结果未确认".into());
        }
        self.ready(&view);
        if self.restore_error.borrow().is_some() {
            self.retry_restore();
        }
        self.observation_changed();
    }

    pub(super) fn drop_file(self: &Rc<Self>, path: &Path) {
        let Some(ui) = self.runtime.ui() else { return };
        if self.runtime.exit_paused() || ui.screen() != PageKey::CrossClipboard || ui.confirm_open() {
            return;
        }
        let first = self.incoming.borrow_mut().drop_file(path);
        if first {
            self.revision.set(self.revision.get().wrapping_add(1));
            ui.clip().focus_draft();
            self.next(&ui);
        }
        let weak = Rc::downgrade(self);
        // Winit 按文件派发，同一次拖放合并成一组标题。
        self.runtime.start(
            Slot::Drop,
            TimerMode::SingleShot,
            Duration::from_millis(80),
            move || {
                if let Some(this) = weak.upgrade() {
                    if let Some(ui) = this.runtime.ui() {
                        this.incoming.borrow_mut().finish_drop();
                        this.next(&ui);
                    }
                }
            },
        );
    }

    fn enqueue(self: &Rc<Self>, ui: &R::Ui, input: Result<Input, String>) {
        self.incoming.borrow_mut().pending.push_back(PendingInput::Ready(input));
        self.revision.set(self.revision.get().wrapping_add(1));
        self.next(ui);
    }

    fn next(self: &Rc<Self>, ui: &R::Ui) {
        let v = ui.clip();
        let input = {
            let mut incoming = self.incoming.borrow_mut();
            let input = incoming.next();
            v.set_preparing(incoming.busy());
            input
        };
        self.ready(&v);
        let Some((id, input)) = input else {
            return;
        };
        self.background(
            move || input.and_then(Input::prepare),
            move |this, ui, result| {
                if !this.incoming.borrow().accepts(id) {
                    return;
                }
                let v = ui.clip();
                match result {
                    Ok(items) => {
                        v.set_error(SharedString::default());
                        let insert = this
                            .draft
                            .borrow_mut()
                            .complete_paste(&v, items, || v.selection());
                        if let Some(text) = insert {
                            v.insert_text(text.into());
                        } else {
                            this.changed(&v);
                        }
                    }
                    Err(e) => v.set_error(e.into()),
                }
                this.incoming.borrow_mut().working = false;
                this.next(ui);
            },
        );
    }
    fn edited(&self, ui: &R::Ui, text: SharedString) {
        let view = ui.clip();
        if text.len() > EDIT_LIMIT {
            self.set_text(&view, text.to_string(), 0);
        } else {
            self.changed(&view);
        }
    }

    fn replace_selection(&self, ui: &R::Ui, insert: &str, a: i32, b: i32) -> i32 {
        let view = ui.clip();
        let (text, pos) = replace(&view.get_draft(), insert, a, b);
        self.set_text(&view, text, pos)
    }

    fn paste(self: &Rc<Self>, ui: &R::Ui) {
        if !self.runtime.exit_paused() {
            self.enqueue(ui, self.runtime.io().paste());
        }
    }

    fn remove_part(&self, ui: &R::Ui, index: i32) {
        let view = ui.clip();
        self.draft.borrow_mut().remove(&view, index);
        self.changed(&view);
    }

    fn edit_part(&self, ui: &R::Ui, index: i32) {
        let view = ui.clip();
        self.draft.borrow_mut().edit(&view, index);
        self.changed(&view);
    }

    fn clear(&self, ui: &R::Ui) {
        self.runtime.stop(Slot::Drop);
        self.incoming.borrow_mut().cancel();
        let view = ui.clip();
        view.set_preparing(false);
        self.draft.borrow_mut().clear(&view);
        self.changed(&view);
    }

    fn save_repository(self: &Rc<Self>, ui: &R::Ui, raw: &str) {
        let next = repository_settings(&self.settings.borrow(), raw);
        match next {
            Ok(settings) => self.configure(ui, settings, true),
            Err(e) => ui.clip().set_error(e.into()),
        }
    }

    fn pause_changed(self: &Rc<Self>, ui: &R::Ui, paused: bool) {
        let mut next = self.settings.borrow().clone();
        next.paused = paused;
        self.configure(ui, next, false);
    }

    fn copy_log(self: &Rc<Self>, index: i32) {
        if self.runtime.exit_paused() {
            return;
        }
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| self.entries().get(i).cloned())
        else {
            return;
        };
        let cancel = self.request.borrow().clone();
        let active = cancel.clone();
        let closed = self.closed.clone();
        let io = self.runtime.io();
        self.background(
            move || {
                copy_record(
                    entry,
                    #[cfg(windows)]
                    |command| {
                        // 委托后台写入也要持有许可；退出时拒绝尚未开始的复制。
                        let permit = closed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *permit || cancel.load(Ordering::Acquire) {
                            return Err("复制日志已取消".into());
                        }
                        io.request_receiver(command)
                    },
                    |text| io.copy(text, &cancel, &closed),
                )
            },
            move |_, ui, result| {
                if active.load(Ordering::Acquire) {
                    return;
                }
                let view = ui.clip();
                match result {
                    Ok(()) => {
                        view.set_status("已复制日志正文".into());
                        view.set_error(SharedString::default());
                    }
                    Err(e) => view.set_error(e.into()),
                }
            },
        );
    }

    fn test_connection(self: &Rc<Self>, ui: &R::Ui, raw: &str) {
        let view = ui.clip();
        if self.runtime.exit_paused() || !view.get_can_test() {
            return;
        }
        let repo = match test_repository(raw) {
            Ok(url) => url.to_owned(),
            Err(e) => {
                view.set_error(e.into());
                return;
            }
        };
        view.set_can_test(false);
        view.set_error(SharedString::default());
        view.set_test_feedback(format!("正在测试 {repo}…").into());
        let token = self.request.borrow().clone();
        let active = token.clone();
        let io = self.runtime.io();
        let label = repo.clone();
        self.background(
            move || io.check(&repo, &token),
            move |_, ui, result| {
                if active.load(Ordering::Acquire) {
                    return;
                }
                let view = ui.clip();
                view.set_can_test(true);
                let feedback = match result {
                    Ok(()) => format!("{label}：连接成功"),
                    Err(error) => format!("{label}：连接失败：{error}"),
                };
                view.set_test_feedback(feedback.into());
            },
        );
    }

    #[cfg(windows)]
    fn to_tray(self: &Rc<Self>) {
        if self.runtime.exit_paused() || self.hiding.replace(true) {
            return;
        }
        let io = self.runtime.io();
        let token = self.request.borrow().clone();
        self.background(
            move || io.tray_ready(),
            move |this, ui, result| {
                this.hiding.set(false);
                if token.load(Ordering::Acquire) || this.runtime.exit_paused()
                    || ui.screen() != PageKey::CrossClipboard || ui.confirm_open()
                {
                    return;
                }
                if matches!(result, Ok(true)) && this.runtime.hide(ui) {
                    this.observation_changed();
                } else {
                    ui.clip().set_error("托盘暂不可用，请使用普通最小化。".into());
                }
            },
        );
    }
}

#[cfg(all(test, windows))]
pub(super) fn unloaded_fixture(ui: &AppWindow) -> Rc<Controller> {
    Controller::new(SlintRuntime::new(ui))
}

pub(super) fn wire(ui: &AppWindow, root: Result<PathBuf, String>) -> Rc<Controller> {
    wire_with_runtime(ui, root, SlintRuntime::new(ui))
}

fn wire_with_runtime<R: Runtime<Ui = AppWindow>>(
    ui: &AppWindow,
    root: Result<PathBuf, String>,
    runtime: R,
) -> Rc<ClipboardController<R>> {
    let controller = ClipboardController::new(runtime);
    let view = ui.clip();
    // 回调不持有窗口或控制器，事件循环结束时即可取消后台请求。
    macro_rules! on {
        ($callback:ident ($($arg:ident),*) => |$this:ident, $ui:ident| $body:expr $(, $default:expr)?) => {{
            let weak = Rc::downgrade(&controller);
            view.$callback(move |$($arg),*| {
                if let Some($this) = weak.upgrade() {
                    if let Some($ui) = $this.runtime.ui() {
                        return $body;
                    }
                }
                ($($default)?)
            });
        }};
    }
    on!(on_edited(text) => |this, ui| this.edited(&ui, text));
    on!(on_replace_selection(insert, a, b) => |this, ui| this.replace_selection(&ui, &insert, a, b), 0);
    on!(on_paste() => |this, ui| this.paste(&ui));
    on!(on_remove_part(index) => |this, ui| this.remove_part(&ui, index));
    on!(on_edit_part(index) => |this, ui| this.edit_part(&ui, index));
    on!(on_clear() => |this, ui| this.clear(&ui));
    on!(on_send() => |this, ui| this.send(&ui));
    on!(on_copy_log(index) => |this, _ui| this.copy_log(index));
    on!(on_save_repository(raw) => |this, ui| this.save_repository(&ui, &raw));
    on!(on_pause_changed(paused) => |this, ui| this.pause_changed(&ui, paused));
    on!(on_test_connection(raw) => |this, ui| this.test_connection(&ui, &raw));
    #[cfg(windows)]
    on!(on_to_tray() => |this, _ui| this.to_tray());
    #[cfg(windows)]
    {
        let weak = Rc::downgrade(&controller);
        ui.on_clip_page_changed(move || {
            if let Some(this) = weak.upgrade() {
                this.observation_changed();
            }
        });
    }
    controller.restore_configuration(root);
    controller
}

#[cfg(windows)]
pub(super) fn restore_hidden_window(ui: &AppWindow) {
    let _ = tray::restore(ui.window());
}
