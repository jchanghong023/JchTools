use super::{AppWindow, ComponentHandle};
use futures_channel::oneshot;
use jchtools_file_server::{availability, local_ips, Config, Item};
use jchtools_foundation::{
    app_exit::{ControlEndpoint, ControlRequestError},
    background_runtime::{FILE_SERVER_APPLY_PREFIX, FILE_SERVER_STATUS_REQUEST},
    logging,
    update_source::{CENTER_IP, PATH as UPDATE_PATH, PORT as UPDATE_PORT},
};
use jchtools_ui::{
    FileServerAction, FileServerDraftRow, FileServerField, FileServerView, FilePreset,
    PageKey,
};
use slint::{Model, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    path::Path,
    rc::Rc,
    time::Duration,
};

type Reply<T> = Result<T, String>;

const PRESETS: [&str; 2] = [UPDATE_PATH, "/omp.exe"];

fn is_exe(file: &str) -> bool {
    Path::new(file).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn is_center_preset(item: &Item) -> bool {
    // 旧版专用选择始终写入中心 IPv4、精确固定路径和 EXE，旧普通项原样保留。
    item.ip == CENTER_IP && PRESETS.contains(&item.path.as_str()) && is_exe(&item.file)
}

fn update_port_hint() -> String {
    format!("更新包固定使用端口 {UPDATE_PORT}。请手动修改统一端口后保存，其他发布项也会使用该端口。")
}

struct Draft {
    revision: u64,
    port: String,
    items: Vec<Item>,
}

impl From<&Config> for Draft {
    fn from(config: &Config) -> Self {
        Self {
            revision: config.revision,
            port: config.port.to_string(),
            items: config.items.clone(),
        }
    }
}

impl Draft {
    fn parsed_port(&self) -> Option<u16> {
        self.port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0 && self.port.bytes().all(|byte| byte.is_ascii_digit()))
    }

    fn matches(&self, config: &Config) -> bool {
        self.revision == config.revision
            && self.parsed_port() == Some(config.port)
            && self.items == config.items
    }

    fn candidate(&self) -> Reply<Config> {
        let port = self.parsed_port().ok_or("端口须为 1 至 65535 的整数")?;
        Ok(Config {
            revision: self.revision,
            port,
            items: self.items.clone(),
        })
    }
}

struct Query {
    generation: u64,
    load_config: bool,
    paths: HashSet<String>,
}

struct Snapshot {
    stored: Option<Reply<Config>>,
    ips: Reply<Vec<String>>,
    files: HashMap<String, Reply<bool>>,
    status: Reply<String>,
}

impl Query {
    fn read(
        mut self,
        load: impl FnOnce() -> Reply<Config>,
        ips: impl FnOnce() -> Reply<Vec<String>>,
        available: impl Fn(&str) -> Reply<bool>,
        status: impl FnOnce() -> Reply<String>,
    ) -> Snapshot {
        // 状态回执排在应用处理之后，随后读取修订，避免把尚未完成的提交判成失败。
        let status = status();
        let stored = self.load_config.then(load);
        if let Some(Ok(config)) = &stored {
            self.paths.extend(config.items.iter().map(|item| item.file.clone()));
        }
        let ips = ips();
        let files = self
            .paths
            .into_iter()
            .filter(|path| !path.is_empty())
            .map(|path| {
                let result = available(&path);
                (path, result)
            })
            .collect();
        Snapshot { stored, ips, files, status }
    }
}

enum Receipt {
    Accepted,
    Rejected(String),
    Indeterminate(String),
}

struct Submission {
    config: Config,
    receipt: Receipt,
}

struct SaveReply {
    submission: Submission,
    stored: Reply<Config>,
}

fn submit(
    config: Config,
    stage: impl FnOnce(&Config) -> Reply<String>,
    apply: impl FnOnce(&str) -> Result<(), ControlRequestError>,
    discard_stage: impl FnOnce(&str) -> Reply<()>,
    load: impl FnOnce() -> Reply<Config>,
) -> Reply<SaveReply> {
    let _operation = logging::operation_span("file_server", "submit_config").entered();
    let id = stage(&config)?;
    tracing::info!(event = "file_server_config_delivery_requested", stage_id = id, revision = config.revision, "向常驻后台提交暂存的发布配置");
    let receipt = match apply(&id) {
        Ok(()) => {
            tracing::info!(event = "file_server_config_delivery_finished", stage_id = id, result = "accepted", "后台已确认保存");
            Receipt::Accepted
        }
        Err(ControlRequestError::NotSent(error)) => {
            tracing::error!(event = "file_server_config_delivery_finished", stage_id = id, result = "not_sent", reason = %logging::safe_error(&error), "未提交发布配置，保留编辑草稿");
            return Err(match discard_stage(&id) {
                Ok(()) => format!("未提交给后台：{error}"),
                Err(cleanup) => format!("未提交给后台：{error}；{cleanup}"),
            });
        }
        Err(ControlRequestError::Rejected(error)) => {
            tracing::error!(event = "file_server_config_delivery_finished", stage_id = id, result = "rejected", reason = %logging::safe_error(&error), "后台拒绝发布配置");
            Receipt::Rejected(match discard_stage(&id) {
                Ok(()) => error,
                Err(cleanup) => format!("{error}；{cleanup}"),
            })
        }
        Err(ControlRequestError::Indeterminate(error)) => {
            tracing::warn!(event = "file_server_config_delivery_finished", stage_id = id, result = "indeterminate", reason = %logging::safe_error(&error), "提交结果待确认，不自动重新发送");
            Receipt::Indeterminate(error)
        }
    };
    Ok(SaveReply {
        submission: Submission { config, receipt },
        stored: load(),
    })
}

#[derive(Default)]
struct PageState {
    draft: Option<Draft>,
    saved: Option<Config>,
    load_error: Option<String>,
    saving: bool,
    submission: Option<Submission>,
    visible: bool,
    generation: u64,
    querying: bool,
    center: bool,
    status: Option<Reply<String>>,
    ips: Option<Reply<Vec<String>>>,
    files: HashMap<String, Reply<bool>>,
    issue: String,
    notice: String,
}

impl PageState {
    fn visibility(&mut self, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        self.generation += 1;
        self.status = None;
        self.ips = None;
        self.files.clear();
        true
    }

    fn query(&mut self) -> Option<Query> {
        if !self.visible || self.querying || self.saving {
            return None;
        }
        self.querying = true;
        let paths = self.saved.iter().flat_map(|config| &config.items)
            .chain(self.draft.iter().flat_map(|draft| &draft.items))
            .map(|item| item.file.as_str())
            .filter(|path| !path.is_empty())
            .collect::<HashSet<_>>();
        Some(Query {
            generation: self.generation,
            load_config: self.saved.is_none() || self.load_error.is_some() || self.submission.is_some(),
            paths: paths.into_iter().map(str::to_owned).collect(),
        })
    }

    fn accept(&mut self, generation: u64, snapshot: Reply<Snapshot>) {
        self.querying = false;
        if !self.visible || generation != self.generation {
            return;
        }
        match snapshot {
            Ok(snapshot) => {
                if let Some(stored) = snapshot.stored {
                    self.load(stored, snapshot.status.is_ok());
                }
                self.status = Some(snapshot.status);
                if let Ok(ips) = &snapshot.ips {
                    self.center = ips.iter().any(|ip| ip == CENTER_IP);
                }
                self.ips = Some(snapshot.ips);
                self.files = snapshot.files;
            }
            Err(error) => self.status = Some(Err(error)),
        }
    }

    fn load(&mut self, result: Reply<Config>, checked_after_status: bool) {
        let config = match result {
            Ok(config) => config,
            Err(error) => {
                self.load_error = Some(error);
                return;
            }
        };
        self.load_error = None;
        if let Some(submission) = &self.submission {
            let committed = !matches!(submission.receipt, Receipt::Rejected(_))
                && submission.config.is_committed(&config);
            if !committed && matches!(submission.receipt, Receipt::Indeterminate(_)) && !checked_after_status {
                return;
            }
            let Some(submission) = self.submission.take() else { return };
            if committed {
                self.draft = Some(Draft::from(&config));
                self.notice = if matches!(submission.receipt, Receipt::Accepted) {
                    "发布配置已保存。"
                } else {
                    "未收到保存成功回执，已重新读取并确认配置保存。"
                }.into();
            } else {
                self.issue = match submission.receipt {
                    Receipt::Accepted => "无法确认此次保存；请重新加载配置。".into(),
                    Receipt::Rejected(error) | Receipt::Indeterminate(error) => format!("未保存本次编辑：{error}"),
                };
            }
        } else if self.draft.is_none() {
            self.draft = Some(Draft::from(&config));
        }
        self.saved = Some(config);
    }

    fn editable(&self) -> bool {
        self.saved.is_some() && !self.saving && self.submission.is_none() && self.load_error.is_none()
    }

    fn can_save(&self) -> bool {
        self.editable() && self.draft.as_ref().zip(self.saved.as_ref())
            .is_some_and(|(draft, saved)| draft.revision == saved.revision
                && (!draft.matches(saved) || !saved.items.is_empty()))
    }

    fn begin_save(&mut self) -> Option<Config> {
        if !self.can_save() {
            return None;
        }
        self.notice.clear();
        match self.draft.as_ref()?.candidate() {
            Ok(candidate) => {
                if PRESETS.iter().any(|path| self.update_index(path).is_some()) && candidate.port != UPDATE_PORT {
                    self.issue = update_port_hint();
                    return None;
                }
                self.issue.clear();
                self.saving = true;
                self.generation += 1;
                self.status = None;
                Some(candidate)
            }
            Err(error) => {
                self.issue = error;
                None
            }
        }
    }

    fn finish_save(&mut self, result: Reply<SaveReply>) {
        self.saving = false;
        match result {
            Ok(reply) => {
                self.submission = Some(reply.submission);
                self.load(reply.stored, false);
            }
            Err(error) => self.issue = format!("未保存本次编辑：{error}"),
        }
    }

    fn discard(&mut self) {
        if self.editable() {
            self.draft = self.saved.as_ref().map(Draft::from);
            self.issue.clear();
            self.notice.clear();
        }
    }

    fn edit(&mut self, index: usize, field: FileServerField, value: String) {
        if !self.editable() {
            return;
        }
        if field == FileServerField::Path && PRESETS.contains(&value.as_str()) && self.center {
            self.issue = "该地址已预留，请在顶部对应项中选择文件。".into();
            return;
        }
        let Some(draft) = self.draft.as_mut() else { return };
        if let Some(item) = draft.items.get(index) {
            let ip = if field == FileServerField::Ip { &value } else { &item.ip };
            let path = if field == FileServerField::Path { &value } else { &item.path };
            let file = if field == FileServerField::File { &value } else { &item.file };
            if field != FileServerField::Port && !is_center_preset(item) && ip == CENTER_IP
                && PRESETS.contains(&path.as_str()) && is_exe(file)
            {
                self.issue = "该地址是中心专用项。请先更改或删除对应的普通发布，再从顶部选择文件。".into();
                return;
            }
        }
        let target = match field {
            FileServerField::Port => Some(&mut draft.port),
            FileServerField::Ip => draft.items.get_mut(index).map(|item| &mut item.ip),
            FileServerField::Path => draft.items.get_mut(index).map(|item| &mut item.path),
            FileServerField::File => draft.items.get_mut(index).map(|item| &mut item.file),
        };
        let Some(target) = target else { return };
        *target = value;
        self.issue.clear();
        self.notice.clear();
    }

    fn change_rows(&mut self, remove: Option<usize>) {
        if !self.editable() {
            return;
        }
        let Some(draft) = self.draft.as_mut() else { return };
        if let Some(index) = remove {
            if index >= draft.items.len() {
                return;
            }
            draft.items.remove(index);
        } else {
            draft.items.push(Item { ip: String::new(), path: String::new(), file: String::new() });
        }
        self.issue.clear();
        self.notice.clear();
    }

    fn update_index(&self, path: &str) -> Option<usize> {
        if !self.center {
            return None;
        }
        self.draft.as_ref()?.items.iter().position(|item| item.path == path && is_center_preset(item))
    }

    fn ordinary_rows(&self) -> impl Iterator<Item = (usize, &Item)> {
        self.draft.iter().flat_map(|draft| &draft.items).enumerate()
            .filter(|(_, item)| !self.center || !is_center_preset(item))
    }

    fn update_file(&self, path: &str) -> Option<&str> {
        let index = self.update_index(path)?;
        Some(self.draft.as_ref()?.items.get(index)?.file.as_str())
    }

    fn preset_conflict(&self, path: &str) -> bool {
        self.ordinary_rows().any(|(_, item)| item.shares_route_with(path))
    }

    fn set_update(&mut self, path: &str, file: Option<String>) {
        if !self.editable() || !self.center {
            return;
        }
        if file.is_some() && self.preset_conflict(path) {
            self.issue = "该地址与普通发布冲突，请先更改普通发布的 URL 路径或删除该项。".into();
            return;
        }
        let existing = self.update_index(path);
        let Some(draft) = self.draft.as_mut() else { return };
        if let Some(file) = file {
            if !is_exe(&file) {
                self.issue = "请选择本地 EXE 文件。".into();
                return;
            }
            let item = Item { ip: CENTER_IP.into(), path: path.into(), file };
            if let Some(index) = existing {
                draft.items[index] = item;
            } else {
                draft.items.push(item);
            }
        } else if let Some(index) = existing {
            draft.items.remove(index);
        }
        self.issue.clear();
        self.notice.clear();
    }

    fn ip_index(&self, ip: &str) -> Option<usize> {
        self.ips.as_ref()?.as_ref().ok()?.iter().position(|local| local == ip)
    }

    fn ip_warning(&self, ip: &str) -> String {
        if ip.is_empty() || self.ip_index(ip).is_some() {
            String::new()
        } else if matches!(self.ips, Some(Ok(_))) {
            format!("{ip} 已不属于本机。请选择当前网卡的 IPv4，保存后重新复制。")
        } else {
            format!("尚未确认本机是否仍有 IPv4 {ip}。")
        }
    }

    fn copyable(&self, item: &Item) -> bool {
        !self.saving && self.submission.is_none() && self.load_error.is_none()
            && self.ip_index(&item.ip).is_some()
    }

    fn copy(
        &self, index: usize, updated: bool, clipboard: impl FnOnce(String) -> Reply<()>,
    ) -> Reply<()> {
        let saved = self.saved.as_ref().ok_or("尚未读取已保存配置")?;
        if !self.draft.as_ref().is_some_and(|draft| draft.matches(saved)) {
            return Err("请先保存发布配置。".into());
        }
        let item = saved.items.get(index).ok_or("未找到已保存发布项")?;
        if self.center && is_center_preset(item) && saved.port != UPDATE_PORT {
            return Err(update_port_hint());
        }
        if !self.copyable(item) {
            return Err("无法确认已保存发布项的当前 IPv4，请检查网卡或重新选择 IPv4 后保存。".into());
        }
        let (download, updated_at) = saved.urls(index)?;
        clipboard(if updated { updated_at } else { download })
    }

    fn copy_action(&mut self, index: usize, updated: bool, clipboard: impl FnOnce(String) -> Reply<()>) {
        match self.copy(index, updated, clipboard) {
            Ok(()) => {
                self.issue.clear();
                self.notice = if updated { "已复制更新时间查询地址。" } else { "已复制下载地址。" }.into();
            }
            Err(error) => {
                self.notice.clear();
                self.issue = error;
            }
        }
    }

    fn file_status(&self, path: &str) -> String {
        match self.files.get(path) {
            Some(Ok(false)) => "文件不存在；生成后可从原地址读取。".into(),
            Some(Err(error)) => format!("文件不可访问：{error}"),
            _ => String::new(),
        }
    }

    fn view(&self) -> FileServerView {
        let status = match &self.status {
            Some(Ok(status)) => status.clone(),
            Some(Err(error)) => format!("后台失联，无法确认实际监听端口：{error}"),
            None => "正在查询实际监听状态…".into(),
        };
        let network = match &self.ips {
            Some(Ok(ips)) if ips.is_empty() => "没有可选择的本机 IPv4。".into(),
            Some(Err(error)) => format!("无法读取本机 IPv4：{error}"),
            _ => String::new(),
        };
        let (configuration, can_discard) = match (&self.load_error, &self.draft, &self.saved) {
            (Some(error), _, _) if self.submission.is_some() => (
                format!("无法确认此次保存，正在重新读取已保存配置：{error}"), false,
            ),
            (Some(error), _, _) => (format!("无法读取已保存配置：{error}"), false),
            (_, _, _) if self.submission.is_some() => (
                "未收到保存成功回执，正在确认已保存修订；不会自动重试。".into(), false,
            ),
            (_, Some(draft), Some(saved)) if draft.revision != saved.revision => (
                "后台配置已变更，请先还原已保存配置，再重新编辑。".into(), self.editable(),
            ),
            (_, Some(draft), Some(saved)) if !draft.matches(saved) => (
                "编辑值尚未保存，保存后即可复制地址。".into(), self.editable(),
            ),
            _ => (String::new(), false),
        };
        let preset = |path: &str| {
            if !self.center { return FilePreset::default(); }
            let file = self.update_file(path);
            let conflict = self.preset_conflict(path);
            let text = match file {
                Some(value) => value,
                None if conflict => "地址与普通发布冲突；请先更改对应普通发布的路径或删除该项。",
                None if self.saved.as_ref().is_some_and(|saved| saved.items.iter().any(|item| item.path == path && is_center_preset(item))) => "保存后停止发布。",
                None => "请选择本地 EXE 文件，保存后发布。",
            };
            FilePreset {
                index: self.update_index(path).and_then(|i| i32::try_from(i).ok()).unwrap_or(-1),
                text: text.into(),
                file_status: self.file_status(file.unwrap_or_default()).into(),
                endpoint: format!("http://{CENTER_IP}:{UPDATE_PORT}{path}").into(),
                can_browse: !conflict,
                can_copy: self.saved.as_ref().is_some_and(|saved| saved.port == UPDATE_PORT),
            }
        };
        FileServerView {
            center: self.center,
            toolbox: preset(PRESETS[0]),
            omp: preset(PRESETS[1]),
            update_warning: if self.center && self.draft.as_ref().is_some_and(|draft| {
                draft.parsed_port() != Some(UPDATE_PORT)
            }) {
                update_port_hint().into()
            } else {
                SharedString::default()
            },
            status: status.into(),
            network: network.into(),
            configuration: configuration.into(),
            issue: self.issue.as_str().into(),
            notice: self.notice.as_str().into(),
            port: self.draft.as_ref().map(|draft| draft.port.as_str()).unwrap_or("").into(),
            can_copy: self.saved.as_ref().zip(self.draft.as_ref()).is_some_and(|(saved, draft)| draft.matches(saved)) && self.editable(),
            editable: self.editable(),
            can_save: self.can_save(),
            can_discard,
            pending: self.saving,
        }
    }

    fn draft_row(&self, item: &Item, index: usize) -> FileServerDraftRow {
        FileServerDraftRow {
            index: i32::try_from(index).unwrap_or(i32::MAX),
            ip_index: self.ip_index(&item.ip).and_then(|i| i32::try_from(i + 1).ok()).unwrap_or(0),
            ip_warning: self.ip_warning(&item.ip).into(),
            path: item.path.as_str().into(),
            file: item.file.as_str().into(),
            file_status: self.file_status(&item.file).into(),
        }
    }
}

fn observing(ui: &AppWindow) -> bool {
    ui.get_active_page() == PageKey::FileServer
        && ui.window().is_visible()
        && !ui.window().is_minimized()
        && !super::exit_paused()
        && !super::exit_stopping()
}

fn background<T: Send + 'static>(
    task: impl FnOnce() -> Reply<T> + Send + 'static,
    done: impl FnOnce(Reply<T>) + 'static,
) {
    let (tx, rx) = oneshot::channel();
    let worker = std::thread::Builder::new().name("file-server-page".into()).spawn(move || {
        let _ = tx.send(task());
    });
    let _ = slint::spawn_local(async move {
        let result = match worker {
            Ok(_) => rx.await.unwrap_or_else(|_| Err("文件服务器页面任务意外结束".into())),
            Err(error) => Err(format!("无法启动文件服务器页面任务：{error}")),
        };
        done(result);
    });
}

fn sync_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: impl Iterator<Item = T>) {
    let mut count = 0;
    for (index, row) in rows.enumerate() {
        match model.row_data(index) {
            Some(old) if old == row => (),
            Some(_) => model.set_row_data(index, row),
            None => model.push(row),
        }
        count = index + 1;
    }
    while count < model.row_count() {
        model.remove(model.row_count() - 1);
    }
}

struct Page {
    ui: slint::Weak<AppWindow>,
    state: RefCell<PageState>,
    draft: Rc<VecModel<FileServerDraftRow>>,
    ips: Rc<VecModel<SharedString>>,
    timer: Timer,
}

impl Page {
    fn render_view(ui: &AppWindow, state: &PageState) {
        let view = state.view();
        if ui.get_file_server_view() != view {
            ui.set_file_server_view(view);
        }
    }

    fn render(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        Self::render_view(ui, &state);
        sync_model(&self.draft, state.ordinary_rows()
            .map(|(index, item)| state.draft_row(item, index)));
        sync_model(&self.ips, std::iter::once("请选择 IPv4".into()).chain(
            state.ips.iter().filter_map(|result| result.as_ref().ok()).flatten()
                .map(|ip| ip.as_str().into()),
        ));
    }

    fn refresh(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.state.borrow_mut().visibility(observing(&ui)) {
            self.render(&ui);
        }
        let Some(query) = self.state.borrow_mut().query() else { return };
        let generation = query.generation;
        let page = Rc::downgrade(self);
        background(
            move || Ok(query.read(Config::load, local_ips, availability, || {
                ControlEndpoint::Background.request(FILE_SERVER_STATUS_REQUEST)
            })),
            move |snapshot| {
                let Some(page) = page.upgrade() else { return };
                let Some(ui) = page.ui.upgrade() else { return };
                let shown = observing(&ui);
                {
                    let mut state = page.state.borrow_mut();
                    state.visibility(shown);
                    state.accept(generation, snapshot);
                }
                if shown {
                    page.render(&ui);
                }
            },
        );
    }

    fn page_changed(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.timer.stop();
        self.refresh();
        if ui.get_active_page() == PageKey::FileServer {
            let page = Rc::downgrade(self);
            self.timer.start(TimerMode::Repeated, Duration::from_secs(2), move || {
                if let Some(page) = page.upgrade() {
                    page.refresh();
                }
            });
        }
    }

    fn edit(&self, index: i32, field: FileServerField, value: String) {
        let Some(ui) = self.interactive() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        let mut state = self.state.borrow_mut();
        state.edit(index, field, value);
        if field != FileServerField::Port {
            if let Some((row, (_, item))) = state.ordinary_rows().enumerate().find(|(_, (i, _))| *i == index) {
                self.draft.set_row_data(row, state.draft_row(item, index));
            }
        }
        Self::render_view(&ui, &state);
    }

    fn interactive(&self) -> Option<AppWindow> {
        self.ui.upgrade().filter(|ui| observing(ui) && ui.get_confirm_kind() == 0)
    }

    fn action(self: &Rc<Self>, action: FileServerAction, index: i32) {
        let Some(ui) = self.interactive() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        match action {
            FileServerAction::Save => self.save(),
            FileServerAction::Discard => self.state.borrow_mut().discard(),
            FileServerAction::Add => self.state.borrow_mut().change_rows(None),
            FileServerAction::Remove => self.state.borrow_mut().change_rows(Some(index)),
            FileServerAction::Browse => self.browse(index, false),
            FileServerAction::UpdateBrowse => self.browse(index, true),
            FileServerAction::UpdateRevoke => self.state.borrow_mut().set_update(PRESETS[index], None),
            FileServerAction::UpdateOpenFolder => {
                let mut state = self.state.borrow_mut();
                if let Some(folder) = state.update_file(PRESETS[index]).and_then(|file| Path::new(file).parent()) {
                    if let Err(error) = open::that(folder) {
                        state.issue = format!("无法打开安装包所在文件夹：{error}");
                    }
                }
            }
        }
        self.render(&ui);
    }

    fn browse(&self, index: usize, update: bool) {
        {
            let state = self.state.borrow();
            if !state.editable() || (update && !state.center) {
                return;
            }
        }
        let title = if update { "选择更新安装包" } else { "选择要发布的文件" };
        let chosen = super::logged_file_dialog(title, None, || {
            let dialog = rfd::FileDialog::new().set_title(title);
            if update {
                dialog.add_filter("EXE 安装包", &["exe"]).pick_file()
            } else {
                dialog.pick_file()
            }
        });
        if let Some(path) = chosen {
            let mut state = self.state.borrow_mut();
            match path.into_os_string().into_string() {
                Ok(path) => {
                    if !update {
                        state.edit(index, FileServerField::File, path);
                    } else {
                        state.set_update(PRESETS[index], Some(path));
                    }
                }
                Err(_) => state.issue = "所选文件的路径不能作为文本保存。".into(),
            }
        }
    }

    fn save(self: &Rc<Self>) {
        let Some(config) = self.state.borrow_mut().begin_save() else { return };
        let page = Rc::downgrade(self);
        background(
            move || submit(
                config,
                Config::stage,
                |id| ControlEndpoint::Background.request_tracked(&format!("{FILE_SERVER_APPLY_PREFIX}{id}")).map(drop),
                Config::discard_stage,
                Config::load,
            ),
            move |result| {
                let Some(page) = page.upgrade() else { return };
                let Some(ui) = page.ui.upgrade() else { return };
                page.state.borrow_mut().finish_save(result);
                page.render(&ui);
                if observing(&ui) {
                    page.refresh();
                }
            },
        );
    }

    fn copy(&self, index: i32, updated: bool) {
        let Some(ui) = self.interactive() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        let mut state = self.state.borrow_mut();
        state.copy_action(index, updated, |text| {
            arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text))
                .map_err(|error| format!("无法写入剪贴板：{error}"))
        });
        Self::render_view(&ui, &state);
    }
}

fn initialize(ui: &AppWindow) -> Rc<Page> {
    let page = Rc::new(Page {
        ui: ui.as_weak(),
        state: RefCell::default(),
        draft: Rc::new(VecModel::default()),
        ips: Rc::new(VecModel::default()),
        timer: Timer::default(),
    });
    ui.set_file_server_draft(page.draft.clone().into());
    ui.set_file_server_ips(page.ips.clone().into());
    ui.on_file_server_edit({
        let page = Rc::clone(&page);
        move |index, field, value| page.edit(index, field, value.to_string())
    });
    ui.on_file_server_action({
        let page = Rc::clone(&page);
        move |action, index| page.action(action, index)
    });
    ui.on_file_server_copy({
        let page = Rc::clone(&page);
        move |index, updated| page.copy(index, updated)
    });
    page
}

pub(super) fn wire(ui: &AppWindow) {
    let page: OnceCell<Rc<Page>> = OnceCell::new();
    let weak = ui.as_weak();
    let navigate = move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_active_page() == PageKey::FileServer {
            page.get_or_init(|| initialize(&ui)).page_changed();
        } else if let Some(page) = page.get() {
            page.page_changed();
        }
    };
    navigate();
    ui.on_file_server_visibility_changed(navigate);
}

#[cfg(test)]
mod tests;
