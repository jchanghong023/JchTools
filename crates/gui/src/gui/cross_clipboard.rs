//! CC：只在首帧之后装配。窗口负责草稿、定时器和剪贴板，Git 与转换在后台运行。
mod convert;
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
        Arc,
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
    body: Option<String>,
}

enum Input {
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
    converting: Cell<bool>,
    sending: Cell<bool>,
    receiving: Cell<bool>,
    revision: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    request: RefCell<Arc<AtomicBool>>,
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

fn replace(text: &str, insert: &str, start: i32, end: i32, multiple_files: bool) -> (String, i32) {
    let offset =
        |n| text.floor_char_boundary(usize::try_from(n).unwrap_or_default().min(text.len()));
    let (a, b) = (offset(start.min(end)), offset(start.max(end)));
    let prefix = &text[..a];
    let new_line = multiple_files && !prefix.is_empty() && !prefix.ends_with(['\n', '\r']);
    let mut result =
        String::with_capacity(text.len() - (b - a) + insert.len() + usize::from(new_line));
    result.push_str(prefix);
    if new_line {
        result.push('\n');
    }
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
        result: Result<String, String>,
    ) {
        let v = ui.global::<ClipBridge<'_>>();
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        let (title, summary, body) = match result {
            Ok(text) => {
                let title = format!("{action}成功");
                let hint = if action == "接收" {
                    "，已写入剪贴板"
                } else {
                    ""
                };
                v.set_status(format!("{time}  {title}，{} 字{hint}", text.chars().count()).into());
                v.set_error(SharedString::default());
                let preview = text
                    .chars()
                    .take(50)
                    .collect::<String>()
                    .replace(['\r', '\n', '\t'], " ");
                (title, preview, Some(text))
            }
            Err(error) => {
                let title = format!("{action}失败");
                v.set_error(format!("{title}：{error}").into());
                (title, error, None)
            }
        };
        let elapsed = started.elapsed().as_millis();
        let bytes = body.as_ref().map_or(0, String::len);
        tracing::info!(event="cross_clipboard_finished", action, ok=body.is_some(), bytes, elapsed_ms=?elapsed, "跨机剪贴板操作结束");
        let mut records = self.records.borrow_mut();
        if body.is_none()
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
            size: if body.is_some() {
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
        let text = v.get_draft();
        v.set_can_send(
            !self.sending.get()
                && !self.converting.get()
                && !v.get_repository().is_empty()
                && text.len() < LIMIT
                && !text.trim().is_empty(),
        );
    }

    fn edited(&self, v: &ClipBridge<'_>, text: &str) {
        self.revision.set(self.revision.get().wrapping_add(1));
        v.set_char_count(count(text.chars().count()));
        v.set_byte_count(count(text.len()));
        self.ready(v);
    }

    fn configure(self: &Rc<Self>, ui: &AppWindow, next: Settings) {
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
        if self.receiving.replace(true) {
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
        self.background(
            move || transport::receive(&repo, &last, &cancel),
            move |this, ui, result| {
                if token.load(Ordering::Acquire) {
                    return;
                }
                match result {
                    Ok(Some((oid, text))) => this.deliver(ui, started, oid, text, 3),
                    other => {
                        this.receiving.set(false);
                        if let Err(e) = other {
                            this.record(ui, "接收", started, Err(e));
                        } else {
                            let v = ui.global::<ClipBridge<'_>>();
                            if v.get_error().starts_with("接收失败：") {
                                v.set_error(SharedString::default());
                            }
                        }
                    }
                }
            },
        );
    }

    fn deliver(
        self: &Rc<Self>,
        ui: &AppWindow,
        started: Instant,
        oid: String,
        text: String,
        retries: u8,
    ) {
        if Clipboard::new()
            .and_then(|mut c| c.set_text(text.as_str()))
            .is_err()
        {
            if retries == 0 {
                self.receiving.set(false);
                self.record(ui, "接收", started, Err("剪贴板被占用，下轮重试".into()));
                return;
            }
            let weak = Rc::downgrade(self);
            let token = self.cancel.borrow().clone();
            Timer::single_shot(Duration::from_millis(100), move || {
                if token.load(Ordering::Acquire) {
                    return;
                }
                if let Some(this) = weak.upgrade() {
                    if let Some(ui) = this.ui.upgrade() {
                        this.deliver(&ui, started, oid, text, retries - 1);
                    }
                }
            });
            return;
        }
        self.receiving.set(false);
        self.record(ui, "接收", started, Ok(text));
        let mut settings = self.settings.borrow_mut();
        let key = settings.key();
        settings.received.insert(key, oid);
        if let Ok(path) = &self.path {
            if let Err(e) = settings.save(path) {
                ui.global::<ClipBridge<'_>>()
                    .set_error(format!("已复制，无法保存接收进度：{e}").into());
            }
        }
    }

    fn send(self: &Rc<Self>, ui: &AppWindow) {
        let v = ui.global::<ClipBridge<'_>>();
        if !v.get_can_send() {
            return;
        }
        let text = v.get_draft().to_string();
        if text.len() >= LIMIT || text.trim().is_empty() {
            return;
        }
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
            move || transport::send(&repo, &text, &token).map(|()| text),
            move |this, ui, result| {
                if active.load(Ordering::Acquire) {
                    return;
                }
                let v = ui.global::<ClipBridge<'_>>();
                this.sending.set(false);
                if result.is_ok() && this.revision.get() == revision {
                    v.set_draft(SharedString::default());
                    this.edited(&v, "");
                }
                this.ready(&v);
                this.record(ui, "发送", started, result);
            },
        );
    }

    pub(super) fn drop_file(self: &Rc<Self>, path: &Path) {
        if self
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
        if !self.converting.get() {
            self.next(ui);
        }
    }

    fn next(self: &Rc<Self>, ui: &AppWindow) {
        let v = ui.global::<ClipBridge<'_>>();
        loop {
            let Some(input) = self.pending.borrow_mut().pop_front() else {
                self.converting.set(false);
                self.ready(&v);
                return;
            };
            if let Input::Text(text) = input {
                v.invoke_insert_text(text.into(), false);
                continue;
            }
            let multiple_files = matches!(&input, Input::Files(paths) if paths.len() > 1);
            self.converting.set(true);
            self.ready(&v);
            v.set_status("正在转换为文字…".into());
            self.background(
                move || match input {
                    Input::Files(paths) => Ok(convert::files(paths)),
                    Input::Image(image) => convert::image(&image).map(|s| (s, Vec::new())),
                    Input::Text(text) => Ok((text, Vec::new())),
                },
                move |this, ui, result| {
                    let v = ui.global::<ClipBridge<'_>>();
                    let (text, errors) = result.unwrap_or_else(|e| (String::new(), vec![e]));
                    if !text.is_empty() {
                        v.invoke_insert_text(text.into(), multiple_files);
                    }
                    v.set_status("转换结束".into());
                    v.set_error(errors.join("；").into());
                    this.next(ui);
                },
            );
            return;
        }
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
        converting: Cell::default(),
        sending: Cell::default(),
        receiving: Cell::default(),
        revision: Cell::default(),
        cancel: RefCell::default(),
        request: RefCell::default(),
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
            this.edited(&ui.global::<ClipBridge<'_>>(), &text);
        }
    });
    let get = action();
    v.on_replace_selection(move |insert, a, b, multiple_files| {
        let Some((this, ui)) = get() else {
            return 0;
        };
        let v = ui.global::<ClipBridge<'_>>();
        let (text, pos) = replace(&v.get_draft(), &insert, a, b, multiple_files);
        v.set_draft(text.as_str().into());
        this.edited(&v, &text);
        pos
    });
    let get = action();
    v.on_paste(move || {
        let Some((this, ui)) = get() else {
            return;
        };
        match Input::paste() {
            Ok(input) => this.enqueue(&ui, input),
            Err(e) => ui.global::<ClipBridge<'_>>().set_error(e.into()),
        }
    });
    let get = action();
    v.on_clear(move || {
        if let Some((this, ui)) = get() {
            let v = ui.global::<ClipBridge<'_>>();
            v.set_draft(SharedString::default());
            this.edited(&v, "");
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
        let Some((this, ui)) = get() else {
            return;
        };
        let records = this.records.borrow();
        let Some(text) = usize::try_from(index)
            .ok()
            .and_then(|i| records.get(i))
            .and_then(|r| r.body.as_deref())
        else {
            return;
        };
        let v = ui.global::<ClipBridge<'_>>();
        if Clipboard::new().and_then(|mut c| c.set_text(text)).is_err() {
            v.set_error("剪贴板被占用，请稍后再复制".into());
        } else {
            v.set_status("已复制日志正文".into());
            v.set_error(SharedString::default());
        }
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
