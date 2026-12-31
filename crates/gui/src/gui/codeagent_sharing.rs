//! 模型共享页面：已保存的接入配置、独立查询及本机管理。
use super::{
    mpsc, wake_event_loop, AppWindow, ComponentHandle, Duration, Instant, Rc, RefCell,
    SharedString, VecModel,
};
use jchtools_codeagent::sharing::{self, Config, Monitor, Snapshot};
use jchtools_ui::PageKey;
use jchtools_ui::{CodeAgentSharing, SharingNodeRow, SharingUsageRow, SoftwareActivityRow};
use slint::{Model, ModelRc};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

type GuiResult<T> = Result<T, String>;
const PAGE_SIZE: usize = 5;
const NODES_POLL: Duration = Duration::from_secs(2);
const MONITOR_POLL: Duration = Duration::from_secs(1);
const SOFTWARE_ACTIVITY_TAB: i32 = 7;
type NodeReport = (String, Vec<sharing::NodeRow>);
type AccountNames = std::collections::BTreeMap<String, String>;

macro_rules! bind {
    ($ui:ident, $state:ident, $method:ident, |$view:ident, $sharing:ident| $body:block) => {{
        let callback = guarded($ui, $state, move |$view, $sharing, ()| $body);
        $ui.global::<CodeAgentSharing<'_>>()
            .$method(move || callback(()));
    }};
    ($ui:ident, $state:ident, $method:ident, $action:expr) => {
        $ui.global::<CodeAgentSharing<'_>>()
            .$method(guarded($ui, $state, $action));
    };
}

mod accounts;
mod editor;
mod reports;
mod trial;
use editor::SaveKind;
use reports::{number, present_nodes};

// 业务回包和页面动作只读写属性，不依赖窗口或事件循环。
macro_rules! sharing_properties {
    ($($field:ident: $ty:ty => $($set:ident)? $(, $get:ident)?;)*) => {
        trait SharingView {
            $(
                $(fn $set(&self, value: $ty);)?
                $(fn $get(&self) -> $ty;)?
            )*
        }

        impl SharingView for CodeAgentSharing<'_> {
            $(
                $(fn $set(&self, value: $ty) { CodeAgentSharing::$set(self, value); })?
                $(fn $get(&self) -> $ty { CodeAgentSharing::$get(self) })?
            )*
        }

        #[cfg(test)]
        #[derive(Default)]
        struct MemoryView {
            $($field: RefCell<$ty>,)*
        }

        #[cfg(test)]
        impl SharingView for MemoryView {
            $(
                $(fn $set(&self, value: $ty) { *self.$field.borrow_mut() = value; })?
                $(fn $get(&self) -> $ty { read_property(&self.$field) })?
            )*
        }

        #[cfg(test)]
        fn read_property<T: Clone>(value: &RefCell<T>) -> T {
            value.borrow().clone()
        }
    };
}

sharing_properties! {
    tab: i32 => set_tab, get_tab;
    software_activity: ModelRc<SoftwareActivityRow> => set_software_activity;
    software_activity_notice: SharedString => set_software_activity_notice;
    software_activity_failed: bool => set_software_activity_failed;
    toast: SharedString => set_toast;
    busy: bool => set_busy, get_busy;
    ready: bool => set_ready, get_ready;
    failed: bool => set_failed;
    status: SharedString => set_status;
    sharing: bool => set_sharing;
    base_url: SharedString => , get_base_url;
    model: SharedString => set_model, get_model;
    models: ModelRc<SharedString> => set_models, get_models;
    model_states: ModelRc<SharedString> => set_model_states, get_model_states;
    is_center: bool => set_is_center, get_is_center;
    catalog_changed: bool => set_catalog_changed;
    catalog_stale: bool => set_catalog_stale;
    selected_index: i32 => set_selected_index;
    default_index: i32 => set_default_index;
    edit_index: i32 => set_edit_index, get_edit_index;
    edit_model: SharedString => set_edit_model, get_edit_model;
    new_model: SharedString => set_new_model, get_new_model;
    capacity: SharedString => set_capacity, get_capacity;
    limit: SharedString => set_limit, get_limit;
    node_status: SharedString => set_node_status;
    node_note: SharedString => set_node_note;
    connected: bool => set_connected;
    active: SharedString => set_active;
    slots_local: SharedString => set_slots_local;
    today: SharedString => set_today;
    today_note: SharedString => set_today_note;
    daily_limit: SharedString => set_daily_limit;
    remaining: SharedString => set_remaining;
    center_running: bool => set_center_running;
    center_issue: SharedString => set_center_issue;
    center_test_busy: bool => set_center_test_busy, get_center_test_busy;
    local_test_busy: bool => set_local_test_busy, get_local_test_busy;
    center_test: SharedString => set_center_test;
    local_test: SharedString => set_local_test;
    center_test_failed: bool => set_center_test_failed;
    local_test_failed: bool => set_local_test_failed;
    node_range: i32 => set_node_range, get_node_range;
    nodes_busy: bool => set_nodes_busy;
    nodes_failed: bool => set_nodes_failed, get_nodes_failed;
    nodes_status: SharedString => set_nodes_status;
    nodes_at: SharedString => set_nodes_at;
    summary: SharedString => set_summary;
    online: SharedString => set_online;
    available: SharedString => set_available;
    used: SharedString => set_used;
    slots: SharedString => set_slots;
    nodes: ModelRc<SharingNodeRow> => set_nodes;
    contribution: bool => set_contribution, get_contribution;
    range: i32 => set_range, get_range;
    usage_busy: bool => set_usage_busy, get_usage_busy;
    usage_failed: bool => set_usage_failed, get_usage_failed;
    usage_status: SharedString => set_usage_status;
    usage_info: SharedString => set_usage_info;
    usage_at: SharedString => set_usage_at;
    usage_total: SharedString => set_usage_total;
    usage_input: SharedString => set_usage_input;
    usage_output: SharedString => set_usage_output;
    usage_count: SharedString => set_usage_count;
    usage_rows: ModelRc<SharingUsageRow> => set_usage_rows;
    usage_prev: bool => set_usage_prev;
    usage_next: bool => set_usage_next;
    usage_page: SharedString => set_usage_page;
    accounts_busy: bool => set_accounts_busy, get_accounts_busy;
    accounts_saving: bool => set_accounts_saving;
    accounts_failed: bool => set_accounts_failed;
    accounts_note: SharedString => set_accounts_note;
    accounts_role: SharedString => set_accounts_role;
    accounts_total: SharedString => set_accounts_total;
    accounts: ModelRc<SharedString> => set_accounts;
    account_filter: SharedString => set_account_filter, get_account_filter;
    account_draft: SharedString => set_account_draft, get_account_draft;
    account_mode: SharedString => set_account_mode, get_account_mode;
    account_summary: SharedString => set_account_summary;
    account_merge: SharedString => set_account_merge;
    account_replace: SharedString => set_account_replace;
    trial_parallel: SharedString => , get_trial_parallel;
    trial_account: SharedString => , get_trial_account;
    trial_active: bool => set_trial_active;
    trial_stopping: bool => set_trial_stopping;
    trial_error: SharedString => set_trial_error;
    trial_total: SharedString => set_trial_total;
    trial_ok: SharedString => set_trial_ok;
    trial_failed: SharedString => set_trial_failed;
    trial_rate: SharedString => set_trial_rate;
    trial_detail: SharedString => set_trial_detail;
    trial_progress: SharedString => set_trial_progress;
    trial_thinking: SharedString => set_trial_thinking;
    trial_answer: SharedString => set_trial_answer;
    trial_lines: ModelRc<SharedString> => set_trial_lines;
}

#[derive(Clone, Copy)]
enum Query {
    Usage,
    Nodes,
    Center,
    Local,
}

enum Command {
    Accounts(u64, accounts::Job),
    Load,
    Monitor(u64, bool),
    Role(u64),
    Nodes(u64, Config, Arc<AtomicBool>),
    SoftwareActivity(u64),
    Names(u64),
    Save(Config, SaveKind),
    Share(Config),
    Usage(u64, Config),
    Center(Config),
    Local(u64, Config),
}

enum Reply {
    Accounts(u64, GuiResult<accounts::Response>),
    Config(GuiResult<Config>, Option<SaveKind>),
    ReloadFailed(String),
    SelectionFailed(String, Option<Config>),
    Role(u64, bool),
    Shared(GuiResult<Config>),
    Monitor(u64, GuiResult<Monitor>, Option<Config>, bool),
    Nodes(u64, GuiResult<NodeReport>),
    Usage(u64, GuiResult<Snapshot>),
    SoftwareActivity(u64, GuiResult<Vec<sharing::SoftwareUsageRow>>),
    Names(u64, AccountNames),
    Center(GuiResult<String>, Option<Config>, Option<String>),
    Local(u64, GuiResult<String>),
}

struct SharingOps {
    accounts: fn(accounts::Job) -> GuiResult<accounts::Response>,
    load: fn() -> GuiResult<Config>,
    monitor: fn(bool) -> GuiResult<Monitor>,
    is_center: fn() -> bool,
    save_catalog: fn(&Config) -> GuiResult<()>,
    save_preferences: fn(&Config) -> GuiResult<()>,
     save_limits: fn(&Config) -> GuiResult<()>,
    save_selection: fn(&Config) -> GuiResult<()>,
    nodes: fn(&Config, &dyn Fn() -> bool) -> GuiResult<NodeReport>,
    usage: fn(&Config) -> GuiResult<Snapshot>,
    software_activity: fn() -> GuiResult<Vec<sharing::SoftwareUsageRow>>,
    names: fn() -> GuiResult<AccountNames>,
    test_center: fn(&Config) -> (GuiResult<String>, Option<String>),
    test_local: fn(&Config) -> GuiResult<String>,
}

const SHARING_OPS: SharingOps = SharingOps {
    accounts: accounts::Job::execute,
    load: sharing::load,
    monitor: sharing::monitor,
    is_center: sharing::is_center,
    save_catalog: sharing::save_catalog,
     save_preferences: |config| sharing::save_preferences(config, super::background::start_resident),
     save_limits: Config::save_limits,
    save_selection: sharing::save_selected_model,
    nodes: sharing::node_report,
    usage: sharing::usage,
    software_activity: sharing::software_usage_report,
    names: sharing::allowlist::local_names,
    test_center: sharing::test_center_with_sync,
    test_local: sharing::test_local,
};

fn reload_after_save(ops: &SharingOps, kind: Option<SaveKind>) -> Reply {
    match (ops.load)() {
        Ok(config) => match kind {
            Some(kind) => Reply::Config(Ok(config), Some(kind)),
            None => Reply::Shared(Ok(config)),
        },
        Err(error) => {
            let setting = match kind {
                Some(SaveKind::Models) => "模型列表",
                Some(SaveKind::Limits) => "共享限制",
                Some(SaveKind::Selection) => "模型选择",
                None => "共享开关",
            };
            tracing::warn!(
                event = "sharing_settings_reload_failed", setting,
                reason = %jchtools_foundation::logging::safe_error(&error),
                "设置已保存，刷新失败，重新读取成功前禁用修改"
            );
            Reply::ReloadFailed(format!(
                "{setting}已保存，但刷新失败。请重新读取配置后再修改：{error}"
            ))
        }
    }
}

fn execute(command: Command, ops: &SharingOps) -> Reply {
    match command {
        Command::Accounts(version, job) => Reply::Accounts(version, (ops.accounts)(job)),
        Command::Load => Reply::Config((ops.load)(), None),
        Command::Names(version) => Reply::Names(version, (ops.names)().unwrap_or_default()),
        Command::SoftwareActivity(version) => {
            Reply::SoftwareActivity(version, (ops.software_activity)())
        }
        Command::Monitor(version, nodes) => Reply::Monitor(
            version,
            (ops.monitor)(nodes),
            (ops.load)().ok(),
            (ops.is_center)(),
        ),
        Command::Role(version) => Reply::Role(version, (ops.is_center)()),
        Command::Nodes(version, config, cancelled) => {
            Reply::Nodes(version, (ops.nodes)(&config, &|| cancelled.load(Ordering::Acquire)))
        }
        Command::Save(config, kind) => {
            let saved = match kind {
                SaveKind::Models => (ops.save_catalog)(&config),
                 SaveKind::Limits => (ops.save_limits)(&config),
                SaveKind::Selection => (ops.save_selection)(&config),
            };
            match saved {
                Err(error) if matches!(kind, SaveKind::Selection) => {
                    Reply::SelectionFailed(error, (ops.load)().ok())
                }
                Err(error) => Reply::Config(Err(error), Some(kind)),
                Ok(()) => reload_after_save(ops, Some(kind)),
            }
        }
        Command::Share(config) => match (ops.save_preferences)(&config) {
            Ok(()) => reload_after_save(ops, None),
            Err(error) => Reply::Shared(Err(error)),
        },
        Command::Usage(version, config) => {
            Reply::Usage(version, (ops.usage)(&config))
        }
        Command::Center(config) => {
            let (result, model) = (ops.test_center)(&config);
            let synced_config = model.as_ref().and_then(|_| (ops.load)().ok());
            Reply::Center(result, synced_config, model)
        }
        Command::Local(version, config) => {
            Reply::Local(version, (ops.test_local)(&config))
        }
    }
}

struct BackgroundWork {
    command: Command,
    replies: mpsc::Sender<Reply>,
}

impl BackgroundWork {
    fn run(self, ops: &SharingOps, wake: impl FnOnce()) {
        if self.replies.send(execute(self.command, ops)).is_ok() {
            wake();
        }
    }
}

pub(super) struct SharingUi {
    sender: mpsc::Sender<Reply>,
    receiver: mpsc::Receiver<Reply>,
    #[cfg(test)]
    outbox: Option<RefCell<Vec<BackgroundWork>>>,
    active: bool,
    config: Option<Config>,
    tab: i32,
    nodes_polled: Option<Instant>,
    nodes_inflight: Option<Arc<AtomicBool>>,
    nodes_time: fn() -> chrono::NaiveTime,
    remote: Option<NodeReport>,
    report_revision: u64,
    probe_revision: u64,
    catalog_ws_revision: u64,
    catalog_ws_online: bool,
    probe_ws_revision: u64,
    center_probe_model_revision: u64,
    monitor_revision: u64,
    pending_monitor: bool,
    polled: Option<Instant>,
    monitor: Option<Monitor>,
    trial: Option<trial::Active>,
    accounts: accounts::Page,
    names: AccountNames,
    account_center: fn() -> bool,
    account_authorize: fn() -> GuiResult<()>,
    usage: Option<Snapshot>,
    page: usize,
}

impl Default for SharingUi {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            sender,
            receiver,
            #[cfg(test)]
            outbox: None,
            active: false,
            config: None,
            tab: 0,
            nodes_polled: None,
            nodes_inflight: None,
            nodes_time: || chrono::Local::now().time(),
            report_revision: 0,
            remote: None,
            probe_revision: 0,
            catalog_ws_revision: 0,
            catalog_ws_online: false,
            probe_ws_revision: 0,
            center_probe_model_revision: 0,
            monitor_revision: 0,
            pending_monitor: false,
            polled: None,
            monitor: None,
            trial: None,
            accounts: accounts::Page::default(),
            names: AccountNames::new(),
            account_center: sharing::allowlist::is_center,
            account_authorize: sharing::allowlist::require_center,
            usage: None,
            page: 0,
        }
    }
}

impl SharingUi {
    fn send(&self, command: Command) {
        let work = BackgroundWork {
            command,
            replies: self.sender.clone(),
        };
        #[cfg(test)]
        if let Some(outbox) = &self.outbox {
            outbox.borrow_mut().push(work);
            return;
        }
        std::thread::spawn(move || work.run(&SHARING_OPS, wake_event_loop));
    }

    fn load(&self, view: &impl SharingView) {
        if !view.get_busy() {
            view.set_busy(true);
            set_status(view, "正在读取模型共享设置…", false);
            self.send(Command::Load);
        }
    }

    fn begin_update(&mut self, view: &impl SharingView, command: Command, note: &str) {
        if !view.get_ready() || view.get_busy() {
            return;
        }
         self.monitor_revision += 1;
         view.set_busy(true);
         view.set_toast("".into());
         set_status(view, note, false);
        self.send(command);
    }

    fn request(&mut self, view: &impl SharingView, query: Query) {
        let Some(config) = self.config.as_ref() else {
            return;
        };
        let command = match query {
            Query::Nodes if self.tab == 1 && self.nodes_inflight.is_none() => {
                if let Some(m) = &self.monitor {
                    if m.center || !m.center_status.is_empty() {
                        self.nodes_polled = None;
                        self.show_local_nodes(view, m);
                        return;
                    }
                }
                self.nodes_polled = Some(Instant::now());
                let cancelled = Arc::new(AtomicBool::new(false));
                self.nodes_inflight = Some(Arc::clone(&cancelled));
                // 后台重试期间保留上次错误和手动重试入口。
                if !view.get_nodes_failed() {
                    view.set_nodes_busy(true);
                    view.set_nodes_status("".into());
                }
                Command::Nodes(self.report_revision, config.clone(), cancelled)
            }
            Query::Usage if self.tab == 2 && !view.get_usage_busy() => {
                view.set_usage_busy(true);
                view.set_usage_failed(false);
                view.set_usage_status(
                    if self.usage.is_some() {
                        "正在刷新，上次成功数据仍可查阅。"
                    } else {
                        "正在读取中心用量…"
                    }
                    .into(),
                );
                Command::Usage(self.report_revision, config.clone())
            }
            Query::Center if !view.get_center_test_busy() && !view.get_busy() => {
                self.probe_ws_revision = self.catalog_ws_revision;
                self.center_probe_model_revision = self.probe_revision;
                view.set_center_test_busy(true);
                view.set_center_test_failed(false);
                view.set_center_test("".into());
                Command::Center(config.clone())
            }
            Query::Local
                if !view.get_local_test_busy()
                    && !view.get_busy()
                    && !view.get_model().is_empty() =>
            {
                view.set_local_test_busy(true);
                view.set_local_test_failed(false);
                view.set_local_test("正在测试本机 CodeAgent…".into());
                Command::Local(self.probe_revision, config.clone())
            }
            _ => return,
        };
        self.send(command);
    }

    fn model_changed(&mut self, view: &impl SharingView, old: &str) {
        if old != view.get_model().as_str() {
            self.probe_revision += 1;
            view.set_local_test_busy(false);
            view.set_center_test("".into());
            view.set_local_test("".into());
            view.set_center_test_failed(false);
            view.set_local_test_failed(false);
        }
    }

    fn sync_catalog(&mut self, view: &impl SharingView, config: Config) {
        let Some(current) = &mut self.config else {
            return;
        };
        if current.models != config.models
            || current.model != config.model
            || current.selected_model != config.selected_model
        {
            current.models = config.models;
            current.model = config.model;
            current.selected_model = config.selected_model;
            let old = view.get_model();
            editor::present_catalog(view, current);
            self.model_changed(view, &old);
        }
    }

    fn saved(
        &mut self,
        view: &impl SharingView,
        result: GuiResult<Config>,
        kind: Option<SaveKind>,
        toggle: bool,
    ) {
        view.set_busy(false);
        self.polled = None;
        let config = match result {
            Ok(c) => c,
            Err(err) => {
                set_status(view, &err, true);
                return;
            }
        };
        let old = view.get_model();
        if toggle {
            editor::present_catalog(view, &config);
        } else {
            editor::present(view, &config, kind);
        }
        self.model_changed(view, &old);
        if matches!(kind, Some(SaveKind::Selection)) {
            view.set_catalog_changed(false);
        }
        view.set_slots_local(config.capacity.to_string().into());
        view.set_daily_limit(
            config
                .daily_limit
                .map_or_else(|| "不限额".into(), number)
                .into(),
        );
        view.set_sharing(config.sharing);
        view.set_ready(true);
        set_status(view, "", false);
        if view.get_tab() == 5 {
            match kind {
                Some(SaveKind::Limits) => view.set_toast("共享限制已保存".into()),
                Some(SaveKind::Models) => view.set_toast("模型列表已保存".into()),
                _ => {}
            }
        } else if toggle && self.active && view.get_tab() == 0 {
            view.set_toast(
                if config.sharing {
                    "本机共享已开启"
                } else {
                    "本机共享已停止"
                }
                .into(),
            );
        }
        self.config = Some(config);
        if toggle {
            self.monitor = None;
        }
        self.present_home(view, "");
    }

    fn present_home(&self, view: &impl SharingView, error: &str) {
        let Some(config) = &self.config else {
            return;
        };
        view.set_center_running(self.monitor.as_ref().is_some_and(|m| m.center));
        view.set_center_issue(
            self.monitor
                .as_ref()
                .map_or("", |m| {
                    if m.center {
                        ""
                    } else {
                        m.center_status.as_str()
                    }
                })
                .into(),
        );
        editor::present_states(view, config, self.monitor.as_ref());
        let Some(m) = &self.monitor else {
            view.set_today("—".into());
            view.set_active("—".into());
            view.set_connected(false);
            view.set_node_status(
                if !config.sharing {
                    "未开启"
                } else if error.is_empty() {
                    "更新中"
                } else {
                    "状态未知"
                }
                .into(),
            );
            view.set_today_note("等待后台状态".into());
            view.set_remaining("".into());
            view.set_node_note(error.into());
            return;
        };
        let limited = config.daily_limit.is_some_and(|n| m.today >= n);
        let mut note = "";
        let retrying = m.node_status.contains("重连");
        if config.sharing && retrying {
            note = &m.node_status;
        }
        let status = if !config.sharing {
            "未开启"
        } else if m.refreshing {
            "刷新中"
        } else if limited {
            "今日已达限"
        } else if m.node_status.starts_with("冷却") {
            &m.node_status
        } else if retrying {
            "自动重连"
        } else if m.node_status.contains("正在连接") {
            "正在连接"
        } else if m.node_status.starts_with("已连接") || m.node_status.starts_with("已接入") {
            if m.active >= config.capacity {
                "已满载"
            } else {
                "已连接"
            }
        } else {
            note = &m.node_status;
            "未连接"
        };
        view.set_connected(status == "已连接");
        view.set_node_status(status.into());
        view.set_node_note(note.into());
        view.set_active(m.active.to_string().into());
        view.set_today(number(m.today).into());
        view.set_today_note(
            if m.incomplete {
                "统计可能不完整"
            } else if !config.sharing && m.today == 0 {
                "开启后开始统计"
            } else {
                "含自动验证用量"
            }
            .into(),
        );
        view.set_remaining(
            match config.daily_limit {
                Some(n) => format!("剩余 {} Token", number(n.saturating_sub(m.today))),
                None => "不限制每日共享量".to_owned(),
            }
            .into(),
        );
    }

    fn show_nodes(&self, view: &impl SharingView, rows: &[sharing::NodeRow], summary: &str) {
        present_nodes(view, rows, summary, &self.names);
        view.set_nodes_failed(false);
        view.set_nodes_status("".into());
        view.set_nodes_at((self.nodes_time)().format("%H:%M:%S").to_string().into());
    }

    fn show_local_nodes(&self, view: &impl SharingView, m: &Monitor) {
        if m.center {
            self.show_nodes(view, &m.nodes, &m.summary);
        } else {
            nodes_error(view, &m.center_status);
        }
    }

    fn apply(&mut self, view: &impl SharingView, reply: Reply) {
        match reply {
            Reply::Accounts(version, result) => {
                self.accounts.accept_reply(view, version, self.report_revision, self.tab == 3 && view.get_tab() == 3, result);
            }
            Reply::Config(result, kind) => self.saved(view, result, kind, false),
            Reply::ReloadFailed(message) => {
                // 已提交后旧配置不能再作为写入基准，改走首次加载的完整恢复路径。
                self.config = None;
                self.monitor = None;
                view.set_ready(false);
                view.set_busy(false);
                view.set_toast("".into());
                set_status(view, &message, true);
            }
            Reply::SelectionFailed(error, config) => {
                if let Some(config) = config {
                    self.sync_catalog(view, config);
                }
                self.saved(view, Err(error), Some(SaveKind::Selection), false);
            }
            Reply::Role(version, center) => {
                self.pending_monitor = false;
                if version == self.monitor_revision && center != view.get_is_center() {
                    editor::present_role(view, center);
                    self.load_names(view);
                }
            }
            Reply::Shared(result) => self.saved(view, result, None, true),
            Reply::Monitor(version, result, config, center) => {
                self.pending_monitor = false;
                if version != self.monitor_revision {
                    return;
                }
                let changed = center != view.get_is_center();
                editor::present_role(view, center);
                if let Some(config) = config {
                    let ws_revision = result.as_ref().map_or(0, |m| m.catalog_ws_revision);
                    let ws_online = result.as_ref().is_ok_and(|m| m.catalog_ws_online);
                    if !center && config.sharing && (ws_revision > self.catalog_ws_revision || ws_online != self.catalog_ws_online) {
                        self.catalog_ws_revision = ws_revision;
                        self.catalog_ws_online = ws_online;
                        self.sync_catalog(view, config);
                        view.set_catalog_stale(!ws_online);
                    } else if !view.get_center_test_busy() {
                        // 主动测试写入的快照由它的结果回包上屏，避免提前使同一次测试失效。
                        self.sync_catalog(view, config);
                    }
                }
                match result {
                    Ok(m) => {
                        view.set_catalog_changed(m.catalog_changed);
                        if self.tab == 1 && (m.center || !m.center_status.is_empty()) {
                            if self.cancel_nodes() {
                                self.report_revision += 1;
                                view.set_nodes_busy(false);
                            }
                            self.remote = None;
                            self.nodes_polled = None;
                            self.show_local_nodes(view, &m);
                        }
                        // 监控中断会清空上一帧，按远端轮询是否已安排判断是否需要恢复。
                        let resume_remote = self.tab == 1 && !m.center && m.center_status.is_empty()
                            && self.nodes_inflight.is_none() && self.nodes_polled.is_none();
                        self.monitor = Some(m);
                        if resume_remote {
                            tracing::info!(event = "sharing_remote_nodes_resumed", "本机不再提供中心快照，恢复远端节点轮询");
                            view.set_nodes_at("".into());
                            view.set_nodes_failed(false);
                            present_nodes(view, &[], "", &self.names);
                            self.request(view, Query::Nodes);
                        }
                        self.present_home(view, "");
                    }
                    Err(err) => {
                        if self.tab == 1 && self.monitor.as_ref().is_some_and(|m| m.center) {
                            if self.cancel_nodes() {
                                self.report_revision += 1;
                            }
                            nodes_error(view, &err);
                        }
                        self.monitor = None;
                        self.present_home(view, &err);
                    }
                }
                if changed {
                    self.load_names(view);
                }
            }
            Reply::Names(version, names) if version == self.report_revision && view.get_is_center() => {
                self.names = names;
                self.refresh_labels(view);
            }
            Reply::Nodes(version, result) if version == self.report_revision => {
                self.nodes_inflight = None;
                view.set_nodes_busy(false);
                if self
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.center || !m.center_status.is_empty())
                {
                    return;
                }
                match result {
                    Ok((summary, rows)) => {
                        self.show_nodes(view, &rows, &summary);
                        self.remote = Some((summary, rows));
                    }
                    Err(err) => {
                        self.remote = None;
                        nodes_error(view, &err);
                    }
                }
            }
            Reply::Usage(version, result) if version == self.report_revision => {
                view.set_usage_busy(false);
                match result {
                    Ok(mut snapshot) => {
                        for range in &mut snapshot.ranges {
                            for rows in [&mut range.employees, &mut range.nodes] {
                                rows.sort_unstable_by(|a, b| {
                                    b.tokens
                                        .total
                                        .cmp(&a.tokens.total)
                                        .then_with(|| a.id.cmp(&b.id))
                                });
                            }
                        }
                        self.usage = Some(snapshot);
                        view.set_usage_failed(false);
                        self.present_usage(view);
                    }
                    Err(error) => {
                        view.set_usage_failed(true);
                        view.set_usage_status(
                            if self.usage.is_some() {
                                format!("{error}；显示上次成功数据。")
                            } else {
                                error
                            }
                            .into(),
                        );
                    }
                }
            }
            Reply::SoftwareActivity(version, result)
                if version == self.report_revision
                    && self.tab == SOFTWARE_ACTIVITY_TAB
                    && view.get_is_center() =>
            {
                match result {
                    Ok(rows) => {
                        view.set_software_activity_notice(
                            if rows.is_empty() { "暂无数据。" } else { "" }.into(),
                        );
                        view.set_software_activity(model_of(
                            rows.into_iter()
                                .map(|row| SoftwareActivityRow {
                                    person: row.person.into(),
                                    product: row.product.into(),
                                    days: row.days.to_string().into(),
                                })
                                .collect(),
                        ));
                    }
                    Err(error) => {
                        view.set_software_activity_failed(true);
                        view.set_software_activity_notice(error.into());
                    }
                }
            }
            Reply::Center(result, config, tested_model) => {
                // 使测试完成前启动的本机快照读取失效，避免回退至旧目录。
                self.monitor_revision += 1;
                self.polled = None;
                // 后到的健康查询仍可报告连通性，但不能覆盖更新的 WS 快照或将它标为过期。
                if self.catalog_ws_revision == self.probe_ws_revision {
                    view.set_catalog_stale(config.is_none());
                    if let Some(mut config) = config {
                        let current = view.get_model();
                        if self.center_probe_model_revision != self.probe_revision
                            && config.models.iter().any(|model| model == current.as_str())
                        {
                            config.selected_model = current.to_string();
                        }
                        self.sync_catalog(view, config);
                        self.present_home(view, "");
                    }
                }
                view.set_center_test_busy(false);
                if tested_model.as_deref().is_none_or(|model| model == view.get_model().as_str()) {
                    view.set_center_test_failed(result.is_err());
                    view.set_center_test(result.unwrap_or_else(|e| e).into());
                }
            }
            Reply::Local(version, result) if version == self.probe_revision => {
                self.polled = None;
                let failed = result.is_err();
                let text: SharedString = result.unwrap_or_else(|e| e).into();
                view.set_local_test_busy(false);
                view.set_local_test_failed(failed);
                if self.active && !failed && matches!(view.get_tab(), 0 | 4) {
                    view.set_toast(text.clone());
                }
                view.set_local_test(text);
            }
            _ => {} // 旧页签和旧模型的迟到响应不能覆盖当前结果。
        }
    }

    fn poll_deadlines(&self, view: &impl SharingView, now: Instant) -> [Option<Instant>; 2] {
        if !self.active || self.config.is_none() {
            return [None, None];
        }
        [
            self.nodes_polled
                .filter(|_| self.tab == 1 && self.nodes_inflight.is_none())
                .map(|last| last + NODES_POLL),
            (matches!(self.tab, 0 | 1 | 2 | 5 | SOFTWARE_ACTIVITY_TAB)
                && !view.get_busy() && !self.pending_monitor)
                .then(|| self.polled.map_or(now, |last| last + MONITOR_POLL)),
        ]
    }

    pub(super) fn next_poll(&self, ui: &AppWindow) -> Option<Instant> {
        self.next_deadline(&ui.global::<CodeAgentSharing<'_>>(), Instant::now)
    }

    fn next_deadline(
        &self,
        view: &impl SharingView,
        clock: impl FnOnce() -> Instant,
    ) -> Option<Instant> {
        let now = clock();
        self.poll_deadlines(view, now)
            .into_iter()
            .flatten()
            .chain(
                self.trial
                    .as_ref()
                    .map(|run| run.next_refresh(view.get_tab(), now)),
            )
            .min()
    }

    fn refresh_labels(&mut self, view: &impl SharingView) {
        match self.tab {
            1 => self.select_node_range(view, view.get_node_range()),
            2 => self.present_usage(view),
            _ => {}
        }
    }

    fn load_names(&mut self, view: &impl SharingView) {
        // 只在进入报表或中心角色改变时读取，不随监控心跳查询名单。
        if !self.names.is_empty() {
            self.names.clear();
            self.refresh_labels(view);
        }
        if matches!(self.tab, 1 | 2) && view.get_is_center() {
            self.send(Command::Names(self.report_revision));
        }
    }

    fn sync_tab(&mut self, view: &impl SharingView) {
        let mut tab = view.get_tab();
        if tab == SOFTWARE_ACTIVITY_TAB && !view.get_is_center() {
            tab = 0;
            view.set_tab(tab);
        }
        if self.tab == tab {
            return;
        }
        if self.tab == 3 {
            self.accounts.reset(view);
        } else if self.tab == SOFTWARE_ACTIVITY_TAB {
            view.set_software_activity(model_of(Vec::new()));
            view.set_software_activity_notice("".into());
        }
        if self.tab == 1 {
            if let Some(monitor) = self.monitor.as_mut() {
                monitor.nodes.clear();
                monitor.summary.clear();
            }
        }
        self.monitor_revision += 1;
        self.polled = None;
        self.tab = tab;
        self.report_revision += 1;
        self.remote = None;
        self.nodes_polled = None;
        self.cancel_nodes();
        view.set_nodes_busy(false);
        view.set_usage_busy(false);
        self.load_names(view);
        if tab == 3 {
            accounts::start(view, self, accounts::Job::Load);
        }
        self.enter_configured_tab(view);
    }

    fn cancel_nodes(&mut self) -> bool {
        self.nodes_inflight.take().is_some_and(|cancelled| {
            cancelled.store(true, Ordering::Release);
            true
        })
    }

    fn enter_configured_tab(&mut self, view: &impl SharingView) {
        if self.config.is_none() {
            return;
        }
        if self.tab == 1 {
            view.set_nodes_status("".into());
            view.set_nodes_failed(false);
            view.set_nodes_at("".into());
            present_nodes(view, &[], "", &self.names);
            self.request(view, Query::Nodes);
        } else if self.tab == 2 {
            self.request(view, Query::Usage);
        } else if self.tab == SOFTWARE_ACTIVITY_TAB {
            view.set_software_activity_failed(false);
            view.set_software_activity_notice("正在读取软件活跃统计…".into());
            self.send(Command::SoftwareActivity(self.report_revision));
        }
    }

    pub(super) fn tab_selected(&mut self, ui: &AppWindow) {
        self.sync_tab(&ui.global::<CodeAgentSharing<'_>>());
    }

    pub(super) fn pump(&mut self, ui: &AppWindow) {
        self.pump_view(
            &ui.global::<CodeAgentSharing<'_>>(),
            ui.get_active_page() == PageKey::CodeAgent,
            Instant::now,
        );
    }

    fn pump_view(&mut self, view: &impl SharingView, active: bool, clock: impl Fn() -> Instant) {
        self.refresh_trial(view);
        if active != self.active {
            self.active = active;
            if active && self.config.is_none() {
                self.load(view);
            } else if !active {
                view.set_tab(0);
                view.set_toast("".into());
            }
        }
        // 先推进页签代际以丢弃旧回包；如果本轮才读到配置，同轮补发当前页签的查询。
        let configured = self.config.is_some();
        self.sync_tab(view);
        while let Ok(reply) = self.receiver.try_recv() {
            self.apply(view, reply);
        }
        if !configured && self.active {
            self.enter_configured_tab(view);
        }
        let now = clock();
        let [nodes_due, monitor_due] = self.poll_deadlines(view, now);
        if nodes_due.is_some_and(|due| due <= now) {
            self.request(view, Query::Nodes);
        }
        if monitor_due.is_some_and(|due| due <= now) {
            self.polled = Some(now);
            self.pending_monitor = true;
            self.send(if matches!(self.tab, 2 | SOFTWARE_ACTIVITY_TAB) {
                Command::Role(self.monitor_revision)
            } else {
                Command::Monitor(self.monitor_revision, self.tab == 1)
            });
        }
    }
}

fn nodes_error(view: &impl SharingView, message: &str) {
    present_nodes(view, &[], "", &AccountNames::new());
    view.set_nodes_busy(false);
    view.set_nodes_failed(true);
    view.set_nodes_status(message.into());
}
fn set_status(view: &impl SharingView, text: &str, failed: bool) {
    view.set_status(text.into());
    view.set_failed(failed);
}

fn model_of<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

// 模态确认、工具切换和退出优先于后台操作；旧页面事件不得再写设置。
fn with_sharing_action(
    state: &RefCell<super::State>,
    page: PageKey,
    confirm_kind: i32,
    action: impl FnOnce(&mut SharingUi),
) {
    if confirm_kind != 0 || page != PageKey::CodeAgent {
        return;
    }
    let mut state = state.borrow_mut();
    if !state.close_after && !super::app_exit::foreground_stopping() {
        action(&mut state.codeagent_sharing);
    }
}

fn guarded<T: 'static>(
    ui: &AppWindow,
    state: &Rc<RefCell<super::State>>,
    action: impl Fn(CodeAgentSharing<'_>, &mut SharingUi, T) + 'static,
) -> impl Fn(T) + 'static {
    let state = Rc::clone(state);
    let weak = ui.as_weak();
    move |arg| {
        if let Some(ui) = weak.upgrade() {
            with_sharing_action(
                &state,
                ui.get_active_page(),
                ui.get_confirm_kind(),
                |sharing| {
                    action(ui.global(), sharing, arg);
                },
            );
        }
    }
}

impl SharingUi {
    fn toggle(&mut self, view: &impl SharingView) {
        if let Some(mut config) = self.config.clone() {
            config.sharing = !config.sharing;
            self.begin_update(view, Command::Share(config), "正在更新共享状态…");
        }
    }

    fn refresh_nodes(&mut self, view: &impl SharingView) {
        if self
            .monitor
            .as_ref()
            .is_some_and(|m| m.center || !m.center_status.is_empty())
        {
            self.polled = None;
        } else {
            if view.get_nodes_failed() && self.cancel_nodes() {
                self.report_revision += 1;
            }
            view.set_nodes_failed(false);
            self.request(view, Query::Nodes);
        }
    }

    fn select_node_range(&self, view: &impl SharingView, range: i32) {
        view.set_node_range(range.clamp(0, 2));
        if let Some((summary, rows)) = &self.remote {
            present_nodes(view, rows, summary, &self.names);
        } else if let Some(m) = &self.monitor {
            if m.center {
                present_nodes(view, &m.nodes, &m.summary, &self.names);
            }
        }
    }

    fn select_range(&mut self, view: &impl SharingView, range: i32) {
        if range == view.get_range() || !(0..=2).contains(&range) {
            return;
        }
        view.set_range(range);
        self.page = 0;
        self.present_usage(view);
    }

    fn view_usage(&mut self, view: &impl SharingView, contribution: bool) {
        if contribution == view.get_contribution() {
            return;
        }
        view.set_contribution(contribution);
        self.page = 0;
        self.present_usage(view);
    }

    fn page_usage(&mut self, view: &impl SharingView, step: i32) {
        self.page = self.page.saturating_add_signed(step as isize);
        self.present_usage(view);
    }
}

fn copy_access(view: &impl SharingView, model: bool, clipboard: impl FnOnce(&str) -> GuiResult<()>) {
    let text = if model { view.get_model() } else { view.get_base_url() };
    if text.is_empty() || (model && view.get_busy()) {
        return;
    }
    let result = clipboard(&text);
    view.set_toast(match result {
        Ok(()) => "已复制到剪贴板".into(),
        Err(error) => format!("无法写入剪贴板：{error}").into(),
    });
}

pub(super) fn wire_sharing(ui: &AppWindow, state: &Rc<RefCell<super::State>>) {
    ui.global::<CodeAgentSharing<'_>>().set_base_url(Config::default().base_url().into());
    bind!(ui, state, on_copy_access, |view, _, model| {
        copy_access(&view, model, |value| {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(value))
                .map_err(|error| error.to_string())
        });
    });
    editor::wire(ui, state);
    accounts::wire(ui, state);
    trial::wire(ui, state);
    bind!(ui, state, on_retry_load, |view, sharing| {
        sharing.load(&view);
    });
    bind!(ui, state, on_toggle_sharing, |view, sharing| {
        sharing.toggle(&view);
    });
    bind!(ui, state, on_test_center, |view, sharing| {
        sharing.request(&view, Query::Center);
    });
    bind!(ui, state, on_test_local, |view, sharing| {
        sharing.request(&view, Query::Local);
    });
    bind!(ui, state, on_refresh_usage, |view, sharing| {
        sharing.request(&view, Query::Usage);
    });
    bind!(ui, state, on_refresh_nodes, |view, sharing| {
        sharing.refresh_nodes(&view);
    });
    bind!(
        ui,
        state,
        on_select_node_range,
        |view, sharing, range: i32| {
            sharing.select_node_range(&view, range);
        }
    );
    bind!(ui, state, on_select_range, |view, sharing, range: i32| {
        sharing.select_range(&view, range);
    });
    bind!(ui, state, on_view_usage, |view, sharing, contribution| {
        sharing.view_usage(&view, contribution);
    });
    bind!(ui, state, on_page_usage, |view, sharing, step| {
        sharing.page_usage(&view, step);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_sharing() -> SharingUi {
        SharingUi {
            outbox: Some(RefCell::new(Vec::new())),
            account_center: || false,
            account_authorize: || Err("仅中心可编辑".into()),
            nodes_time: || chrono::NaiveTime::from_hms_opt(10, 15, 30).unwrap_or_default(),
            ..SharingUi::default()
        }
    }

    pub(super) fn isolated() -> (SharingUi, MemoryView) {
        (isolated_sharing(), MemoryView::default())
    }

    pub(super) fn controller_model() -> (AppWindow, Rc<RefCell<crate::gui::State>>) {
        let model = crate::gui::model_fixture::model();
        model.set_active_page(PageKey::CodeAgent);
        let mut state = super::super::run::initial_state();
        state.codeagent_sharing = isolated_sharing();
        (model, Rc::new(RefCell::new(state)))
    }

    fn take_work(state: &SharingUi) -> Vec<BackgroundWork> {
        state.outbox.as_ref().map_or_else(Vec::new, RefCell::take)
    }

    pub(super) fn take_commands(state: &SharingUi) -> Vec<Command> {
        take_work(state)
            .into_iter()
            .map(|work| work.command)
            .collect()
    }

    fn config() -> Config {
        Config {
            model: "first".into(),
            selected_model: "first".into(),
            models: vec!["first".into(), "second".into()],
            capacity: 2,
            daily_limit: Some(1_000),
            sharing: true,
            ..Config::default()
        }
    }

    fn attempt(state: &mut SharingUi, view: &MemoryView, r: Reply) {
        state.apply(view, r);
    }

    const ISOLATED_OPS: SharingOps = SharingOps {
        accounts: |_| panic!("测试没有提供白名单结果"),
        load: || panic!("测试没有提供设置"),
        monitor: |_| panic!("测试没有提供后台状态"),
        is_center: || panic!("测试没有提供节点角色"),
        save_catalog: |_| panic!("测试没有提供目录保存结果"),
        save_preferences: |_| panic!("测试没有提供设置保存结果"),
         save_limits: |_| panic!("测试没有提供限制保存结果"),
        save_selection: |_| panic!("测试没有提供选择保存结果"),
        nodes: |_, _| panic!("测试没有提供节点列表"),
        usage: |_| panic!("测试没有提供用量数据"),
        software_activity: || panic!("测试没有提供软件活跃数据"),
        names: || Ok(AccountNames::new()),
        test_center: |_| panic!("测试没有提供中心连通性"),
        test_local: |_| panic!("测试没有提供本机连通性"),
    };

    #[test]
    fn local_names_label_account_and_node_views_without_changing_usage_keys() {
        let (mut state, view) = isolated();
        state.config = Some(config());
        state.monitor = Some(Monitor {
            center: true,
            nodes: vec![sharing::NodeRow { login: "Demo001".into(), ..Default::default() }],
            ..Default::default()
        });
        view.set_is_center(true);
        view.set_tab(1);
        state.sync_tab(&view);
        let names = AccountNames::from([("demo001".into(), "样例甲".into())]);
        state.apply(&view, Reply::Names(state.report_revision, names.clone()));
        assert_eq!(view.nodes.borrow().row_data(0).unwrap().login.as_str(), "样例甲（Demo001）");

        view.set_tab(2);
        state.sync_tab(&view);
        let mut usage = Snapshot::default();
        usage.ranges[0].employees.push(sharing::UsageRow { id: "DEMO001".into(), ..Default::default() });
        usage.ranges[0].nodes.push(sharing::UsageRow {
            id: "node-id".into(), login: "demo001".into(), ..Default::default()
        });
        state.apply(&view, Reply::Names(state.report_revision, names));
        state.apply(&view, Reply::Usage(state.report_revision, Ok(usage)));
        assert_eq!(view.usage_rows.borrow().row_data(0).unwrap().name.as_str(), "样例甲（DEMO001）");
        state.view_usage(&view, true);
        let row = view.usage_rows.borrow().row_data(0).unwrap();
        assert_eq!(row.login.as_str(), "样例甲（demo001）");
        assert_eq!(row.id.as_str(), "node-id");
        state.apply(&view, Reply::Names(state.report_revision, AccountNames::new()));
        assert_eq!(view.usage_rows.borrow().row_data(0).unwrap().login.as_str(), "demo001");
    }

    #[test]
    fn software_activity_refreshes_on_reentry_and_separates_empty_and_failed_reads() {
        let (mut state, view) = isolated();
        state.config = Some(config());
        view.set_tab(SOFTWARE_ACTIVITY_TAB);
        state.sync_tab(&view);
        assert_eq!(view.get_tab(), 0);
        assert!(take_work(&state).is_empty());

        view.set_is_center(true);
        view.set_tab(SOFTWARE_ACTIVITY_TAB);
        state.sync_tab(&view);
        let initial = state.report_revision;
        state.apply(&view, Reply::SoftwareActivity(initial, Ok(Vec::new())));
        assert_eq!(view.software_activity_notice.borrow().as_str(), "暂无数据。");

        view.set_tab(0);
        state.sync_tab(&view);
        view.set_tab(SOFTWARE_ACTIVITY_TAB);
        state.sync_tab(&view);
        let current = state.report_revision;
        state.apply(&view, Reply::SoftwareActivity(current, Err("统计无法读取".into())));
        state.apply(&view, Reply::SoftwareActivity(initial, Ok(Vec::new())));
        assert!(*view.software_activity_failed.borrow());
        assert_eq!(view.software_activity_notice.borrow().as_str(), "统计无法读取");

        view.set_tab(0);
        state.sync_tab(&view);
        view.set_tab(SOFTWARE_ACTIVITY_TAB);
        state.sync_tab(&view);
        state.apply(&view, Reply::SoftwareActivity(
            state.report_revision,
            Ok(vec![sharing::SoftwareUsageRow {
                person: "样例甲（0001）".into(),
                product: "OMP".into(),
                days: 12,
            }]),
        ));
        let row = view.software_activity.borrow().row_data(0).unwrap();
        assert_eq!((row.person.as_str(), row.product.as_str(), row.days.as_str()), ("样例甲（0001）", "OMP", "12"));
        assert!(!*view.software_activity_failed.borrow());
        assert!(view.software_activity_notice.borrow().is_empty());
    }

    #[test]
    fn start_retries_after_settings_failure_and_refreshes_from_the_worker_reply() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        wire_sharing(&model, &state);
        let now = Instant::now();
        let take = || take_work(&state.borrow().codeagent_sharing).pop();
        let drain = || {
            state
                .borrow_mut()
                .codeagent_sharing
                .pump_view(&view, true, || now)
        };
        state.borrow_mut().codeagent_sharing.pump(&model);
        let Some(first) = take() else {
            panic!("应加载设置");
        };
        first.run(
            &SharingOps {
                load: || Err("设置损坏".into()),
                ..ISOLATED_OPS
            },
            drain,
        );
        assert!(!view.get_ready());
        assert!(!view.get_busy());
        assert_eq!(view.get_status().as_str(), "设置损坏");
        view.invoke_test_local();
        assert!(take().is_none(), "无有效配置时不得测试模型");
        assert!(state.borrow().codeagent_sharing.next_poll(&model).is_none());

        view.invoke_retry_load();
        let Some(retry) = take() else {
            panic!("修复后应可重新加载");
        };
        let ops = SharingOps {
            load: || Ok(config()),
            monitor: |_| {
                Ok(Monitor {
                    node_status: "已连接中心".into(),
                    today: 1_001,
                    ..Monitor::default()
                })
            },
            is_center: || false,
            ..ISOLATED_OPS
        };
        retry.run(&ops, drain);
        assert!(view.get_ready());
        assert!(!view.get_failed());
        assert_eq!(view.get_node_status().as_str(), "更新中");
        let Some(monitor) = take() else {
            panic!("配置生效后应开始读取后台状态");
        };
        monitor.run(&ops, drain);
        assert_eq!(view.get_node_status().as_str(), "今日已达限");
        assert_eq!(view.get_today().as_str(), "1,001");
        assert_eq!(view.get_remaining().as_str(), "剩余 0 Token");
        assert!(take().is_none());
        assert!(state.borrow().codeagent_sharing.next_poll(&model).is_some());
    }

    #[test]
    fn stale_tool_actions_do_not_toggle_sharing_during_confirmation_or_exit() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(config()), None, false);
        wire_sharing(&model, &state);
        model.set_active_page(PageKey::Organizer);
        view.invoke_toggle_sharing();
        model.set_active_page(PageKey::CodeAgent);
        model.set_confirm_kind(2);
        view.invoke_toggle_sharing();
        model.set_confirm_kind(0);
        state.borrow_mut().close_after = true;
        view.invoke_toggle_sharing();
        assert!(take_work(&state.borrow().codeagent_sharing).is_empty());
        assert!(!view.get_busy());
        assert!(view.get_sharing());

        state.borrow_mut().close_after = false;
        view.invoke_toggle_sharing();
        let Some(work) = take_work(&state.borrow().codeagent_sharing).pop() else {
            panic!("应更新共享");
        };
        work.run(
            &SharingOps {
                save_preferences: |candidate| {
                    if candidate.sharing {
                        Err("共享未关闭".into())
                    } else {
                        Ok(())
                    }
                },
                load: || {
                    Ok(Config {
                        sharing: false,
                        ..config()
                    })
                },
                ..ISOLATED_OPS
            },
            || state.borrow_mut().codeagent_sharing.pump(&model),
        );
        assert!(!view.get_sharing());
        assert!(!view.get_busy());
        assert_eq!(view.get_toast().as_str(), "本机共享已停止");
    }

    #[test]
    fn return_to_accounts_reloads_and_a_previous_visit_cannot_replace_the_new_list() {
        let (mut state, view) = isolated();
        state.toggle(&view);
        view.set_tab(3);
        state.sync_tab(&view);
        let Some(first) = take_commands(&state).pop() else {
            panic!("账号页应读取数据");
        };
        assert!(view.get_accounts_busy());

        let ops = SharingOps {
            accounts: |_| Ok(accounts::Response::Rows(vec!["上一次账号".into()], "")),
            ..ISOLATED_OPS
        };
        let previous = execute(first, &ops);
        view.set_tab(0);
        state.sync_tab(&view);
        assert!(!*view.accounts_busy.borrow());
        view.set_tab(3);
        state.sync_tab(&view);
        let Some(second) = take_commands(&state).pop() else {
            panic!("再次进入应重新读取");
        };
        let ops = SharingOps {
            accounts: |_| Ok(accounts::Response::Rows(vec!["当前账号".into()], "")),
            ..ISOLATED_OPS
        };
        state.apply(&view, execute(second, &ops));
        state.apply(&view, previous);
        assert_eq!(
            view.accounts
                .borrow()
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
            ["当前账号"]
        );
        assert!(!*view.accounts_busy.borrow());
    }

    #[test]
    fn command_save_does_not_reload_after_failure_and_uses_returned_config_after_success() {
        let (mut state, view) = isolated();
        state.saved(&view, Ok(config()), None, false);
        let ops = SharingOps {
            load: || {
                Ok(Config {
                    sharing: false,
                    capacity: 6,
                    ..config()
                })
            },
            save_preferences: |candidate| {
                if candidate.sharing {
                    Err("设置不可写".into())
                } else {
                    Ok(())
                }
            },
            save_limits: |candidate| {
                if candidate.sharing {
                    Err("设置不可写".into())
                } else {
                    Ok(())
                }
            },
            save_catalog: |_| Err("目录不允许写入".into()),
            ..ISOLATED_OPS
        };
        for (kind, expected) in [
            (SaveKind::Models, "目录不允许写入"),
            (SaveKind::Limits, "设置不可写"),
        ] {
            let ops = SharingOps {
                load: || panic!("保存失败时不应读取设置"),
                ..ops
            };
            state.apply(&view, execute(Command::Save(config(), kind), &ops));
            assert_eq!(view.status.borrow().as_str(), expected);
            assert_eq!(view.get_capacity().as_str(), "2");
        }
        state.apply(&view, execute(Command::Save(config(), SaveKind::Selection), &SharingOps {
            save_selection: |_| Err("该模型已移除".into()),
            load: || Ok(Config {
                models: vec!["second".into()],
                model: "second".into(),
                selected_model: "second".into(),
                ..config()
            }),
            ..ops
        }));
        assert_eq!(view.status.borrow().as_str(), "该模型已移除");
        assert_eq!(view.get_model().as_str(), "second");
        state.toggle(&view);
        let Some(job @ Command::Share(_)) = take_commands(&state).pop() else {
            panic!("共享开关应请求后台保存");
        };
        assert!(*view.sharing.borrow(), "操作完成前保留生效值");
        state.apply(&view, execute(job, &ops));
        assert!(!*view.sharing.borrow(), "使用后台保存后的生效值");
        assert_eq!(view.slots_local.borrow().as_str(), "6");
    }

    #[test]
    fn committed_settings_block_writes_until_a_full_reload_succeeds() {
        let ops = SharingOps {
             save_preferences: |_| Ok(()),
             save_limits: |_| Ok(()),
             load: || Err("文件暂时不可读".into()),
            ..ISOLATED_OPS
        };
        for command in [
            Command::Share(Config {
                sharing: false,
                ..config()
            }),
            Command::Save(
                Config {
                    capacity: 6,
                    ..config()
                },
                SaveKind::Limits,
            ),
        ] {
            let (mut state, view) = isolated();
            state.saved(&view, Ok(config()), None, false);
            state.begin_update(&view, command, "正在保存");
            let job = take_commands(&state).pop().unwrap();
            state.apply(&view, execute(job, &ops));
            assert!(view.status.borrow().contains("已保存"));
            assert!(view.status.borrow().contains("文件暂时不可读"));
            assert!(!view.get_busy());
            assert!(!view.get_ready());
            state.toggle(&view);
            assert!(take_commands(&state).is_empty());

            state.load(&view);
            let retry = take_commands(&state).pop().unwrap();
            state.apply(&view, execute(retry, &ops));
            assert!(!view.get_ready());
            state.load(&view);
            let retry = take_commands(&state).pop().unwrap();
            state.apply(
                &view,
                execute(
                    retry,
                    &SharingOps {
                        load: || {
                            Ok(Config {
                                sharing: false,
                                capacity: 6,
                                daily_limit: None,
                                ..config()
                            })
                        },
                        ..ISOLATED_OPS
                    },
                ),
            );
            assert!(view.get_ready());
            assert!(!*view.sharing.borrow());
            assert_eq!(view.get_capacity().as_str(), "6");
            assert!(view.get_limit().is_empty());
            state.toggle(&view);
            let Some(Command::Share(next)) = take_commands(&state).pop() else {
                panic!("重新读取后应可继续修改");
            };
            assert!(next.sharing);
            assert_eq!(next.capacity, 6);
            assert_eq!(next.daily_limit, None);
        }
    }

    #[test]
    fn center_test_loads_synced_directory_only_when_backend_reports_sync() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        wire_sharing(&model, &state);
        let apply = |job, ops: &SharingOps| {
            state
                .borrow_mut()
                .codeagent_sharing
                .apply(&view, execute(job, ops))
        };
        let work = || take_commands(&state.borrow().codeagent_sharing).pop();
        apply(
            Command::Load,
            &SharingOps {
                load: || Ok(config()),
                ..ISOLATED_OPS
            },
        );
        view.invoke_test_center();
        let Some(job) = work() else {
            panic!("缺少中心测试请求");
        };
        let ops = SharingOps {
            test_center: |_| (Ok("中心可用".into()), None),
            load: || panic!("目录未同步时不可覆盖"),
            ..ISOLATED_OPS
        };
        apply(job, &ops);
        assert_eq!(view.get_center_test().as_str(), "中心可用");
        assert!(view.get_catalog_stale());

        view.invoke_test_center();
        let Some(job) = work() else {
            panic!("缺少中心测试请求");
        };
        let ops = SharingOps {
            test_center: |_| (Ok("目录已同步".into()), Some("first".into())),
            load: || {
                Ok(Config {
                    selected_model: "second".into(),
                    ..config()
                })
            },
            ..ops
        };
        apply(job, &ops);
        assert!(!view.get_catalog_stale());
        assert_eq!(view.get_model().as_str(), "second");

        view.invoke_test_local();
        let Some(job) = work() else {
            panic!("缺少本机测试请求");
        };
        let ops = SharingOps {
            test_local: |cfg| Err(format!("{} 不可用", cfg.selected_model)),
            ..ops
        };
        apply(job, &ops);
        assert_eq!(view.get_local_test().as_str(), "second 不可用");

        view.set_tab(2);
        state.borrow_mut().codeagent_sharing.tab = 2;
        view.invoke_refresh_usage();
        let Some(job) = work() else {
            panic!("缺少用量查询");
        };
        apply(
            job,
            &SharingOps {
                usage: |_| Err("查询超时".into()),
                ..ops
            },
        );
        assert_eq!(view.get_usage_status().as_str(), "查询超时");
    }

    #[test]
    fn reports_change_range_from_cached_data_and_local_refresh_only_invalidates_monitor() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        wire_sharing(&model, &state);
        {
            let mut state = state.borrow_mut();
            let sharing = &mut state.codeagent_sharing;
            sharing.active = true;
            sharing.saved(&view, Ok(config()), None, false);
            view.set_tab(1);
            sharing.sync_tab(&view);
        }
        let work = || take_commands(&state.borrow().codeagent_sharing).pop();
        let Some(job) = work() else {
            panic!("缺少节点查询");
        };
        fn node() -> sharing::NodeRow {
            let mut row = sharing::NodeRow::default();
            row.metrics[2].success = "99%".into();
            row
        }
        let ops = SharingOps {
            nodes: |_, _| Ok(("远程统计".into(), vec![node()])),
            monitor: |_| {
                Ok(Monitor {
                    center: true,
                    nodes: vec![node()],
                    summary: "本机统计".into(),
                    ..Monitor::default()
                })
            },
            is_center: || true,
            load: || Ok(config()),
            ..ISOLATED_OPS
        };
        let success = || {
            view.get_nodes()
                .row_data(0)
                .map(|row| row.success.to_string())
        };
        let apply = |job| {
            state
                .borrow_mut()
                .codeagent_sharing
                .apply(&view, execute(job, &ops))
        };
        apply(job);
        assert_eq!(success().as_deref(), Some("—"));
        assert_eq!(view.get_nodes_at().as_str(), "10:15:30");
        view.invoke_select_node_range(5);
        assert_eq!(success().as_deref(), Some("99%"));
        let monitor_revision = state.borrow().codeagent_sharing.monitor_revision;
        apply(Command::Monitor(monitor_revision, true));
        let report_revision = state.borrow().codeagent_sharing.report_revision;
        assert!(matches!(work(), Some(Command::Names(v)) if v == report_revision));
        view.invoke_select_node_range(-5);
        assert_eq!(success().as_deref(), Some("—"));
        state.borrow_mut().codeagent_sharing.polled = Some(Instant::now());
        view.invoke_refresh_nodes();
        assert!(work().is_none());
        assert_eq!(view.get_summary().as_str(), "本机统计");
        assert!(state.borrow().codeagent_sharing.polled.is_none());

        let mut snapshot = Snapshot::default();
        snapshot.ranges[1].employees = (0..6)
            .map(|i| sharing::UsageRow {
                id: format!("用户{i}"),
                ..Default::default()
            })
            .collect();
        snapshot.ranges[1].nodes.push(sharing::UsageRow {
            ip: "192.0.2.1".into(),
            ..Default::default()
        });
        state.borrow_mut().codeagent_sharing.usage = Some(snapshot);
        view.invoke_select_range(1);
        view.invoke_page_usage(1);
        assert_eq!(view.get_usage_page().as_str(), "2 / 2");
        view.invoke_select_range(1);
        view.invoke_select_range(5);
        assert_eq!(view.get_usage_page().as_str(), "2 / 2");
        view.invoke_view_usage(true);
        view.invoke_view_usage(true);
        assert_eq!(view.get_usage_page().as_str(), "1 / 1");
        view.invoke_page_usage(-1);
        let names: Vec<_> = view
            .get_usage_rows()
            .iter()
            .map(|row| row.name.to_string())
            .collect();
        assert_eq!(names, ["192.0.2.1"]);
    }

    #[test]
    fn loading_then_entering_a_tab_in_one_pump_and_leaving_rejects_late_reports() {
        let (mut state, view) = isolated();
        let now = Instant::now();
        view.set_tab(2);
        assert_eq!(state.next_deadline(&view, || now), None);
        state.pump_view(&view, true, || now);
        state.load(&view);
        assert!(matches!(take_commands(&state).as_slice(), [Command::Load]));
        assert!(view.get_busy());
        assert!(state.sender.send(Reply::Config(Ok(config()), None)).is_ok());
        state.pump_view(&view, true, || now);
        assert!(view.get_ready());
        let rev = state.report_revision;
        assert!(matches!(
            take_commands(&state).as_slice(),
            [Command::Usage(_, _), Command::Role(1)]
        ));
        assert_eq!(view.usage_status.borrow().as_str(), "正在读取中心用量…");
        assert_eq!(state.next_deadline(&view, || now), None);
        state.pump_view(&view, false, || now);
        assert_eq!(view.get_tab(), 0);
        attempt(&mut state, &view, Reply::Usage(rev, Err("旧结果".into())));
        assert!(!view.get_usage_failed());
        assert!(!view.get_usage_busy());
        assert!(view.toast.borrow().is_empty());
        assert!(take_commands(&state).is_empty());
    }

    #[test]
    fn usage_sorts_ties_by_id_and_keeps_the_last_snapshot_on_failure() {
        let (mut state, view) = isolated();
        state.config = Some(config());
        state.tab = 2;
        state.request(&view, Query::Usage);
        state.request(&view, Query::Usage);
        assert_eq!(take_commands(&state).len(), 1);
        let mut stats = Snapshot::default();
        let row = |id: &str, total| sharing::UsageRow {
            id: id.into(),
            tokens: sharing::Totals {
                total,
                ..Default::default()
            },
            ..Default::default()
        };
        stats.ranges[0].employees = vec![row("b", 10), row("c", 20), row("a", 10)];
        stats.ranges[0].nodes = vec![row("y", 3), row("x", 3)];
        attempt(&mut state, &view, Reply::Usage(0, Ok(stats)));
        assert_eq!(
            view.usage_rows
                .borrow()
                .iter()
                .map(|r| r.name.to_string())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert_eq!(view.usage_total.borrow().as_str(), "40");
        state.request(&view, Query::Usage);
        assert_eq!(
            view.usage_status.borrow().as_str(),
            "正在刷新，上次成功数据仍可查阅。"
        );
        attempt(&mut state, &view, Reply::Usage(0, Err("中心不可用".into())));
        assert!(view.get_usage_failed());
        assert_eq!(
            view.usage_status.borrow().as_str(),
            "中心不可用；显示上次成功数据。"
        );
        assert_eq!(view.usage_total.borrow().as_str(), "40");

        let (mut empty, view) = isolated();
        attempt(&mut empty, &view, Reply::Usage(0, Err("尚无数据".into())));
        assert_eq!(view.usage_status.borrow().as_str(), "尚无数据");
    }

    #[test]
    fn node_monitor_takes_precedence_over_an_inflight_remote_report() {
        let (mut state, view) = isolated();
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        let revision = state.report_revision;
        let monitor_version = state.monitor_revision;
        assert!(*view.nodes_busy.borrow());
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Err("暂不可用".into())),
        );
        assert!(*view.nodes_failed.borrow());
        state.refresh_nodes(&view);
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Ok(("远端".into(), vec![]))),
        );
        assert_eq!(view.summary.borrow().as_str(), "远端");
        state.request(&view, Query::Nodes);
        attempt(
            &mut state,
            &view,
            Reply::Monitor(
                monitor_version,
                Ok(Monitor {
                    center: true,
                    summary: "本机".into(),
                    ..Monitor::default()
                }),
                None,
                true,
            ),
        );
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Ok(("过时".into(), vec![]))),
        );
        assert_eq!(view.summary.borrow().as_str(), "本机");
        assert!(!*view.nodes_busy.borrow());
        assert!(state.remote.is_none());
        state.request(&view, Query::Nodes);
        assert_eq!(view.summary.borrow().as_str(), "本机");
        attempt(
            &mut state,
            &view,
            Reply::Monitor(monitor_version, Err("中心停止".into()), None, true),
        );
        assert_eq!(view.nodes_status.borrow().as_str(), "中心停止");
        assert_eq!(view.node_status.borrow().as_str(), "状态未知");

        attempt(
            &mut state,
            &view,
            Reply::Monitor(
                monitor_version,
                Ok(Monitor {
                    center_status: "启动失败".into(),
                    ..Monitor::default()
                }),
                None,
                true,
            ),
        );
        assert_eq!(view.nodes_status.borrow().as_str(), "启动失败");
        state.select_node_range(&view, 2);
        assert!(*view.nodes_failed.borrow(), "切换范围不能清除中心启动错误");
        assert_eq!(view.nodes_status.borrow().as_str(), "启动失败");
        let revision = state.report_revision;
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Ok(("不应覆盖".into(), vec![]))),
        );
        assert_eq!(view.nodes_status.borrow().as_str(), "启动失败");
    }

    #[test]
    fn failed_node_refresh_keeps_error_while_background_poll_continues() {
        let (mut state, view) = isolated();
        let message = "中心节点状态不可用：服务不可用，请检查地址和网络连接";
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        let revision = state.report_revision;
        assert!(*view.nodes_busy.borrow());
        assert!(matches!(
            take_commands(&state).as_slice(),
            [Command::Nodes(version, _, _)] if *version == revision
        ));
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Err(message.into())),
        );
        assert!(!*view.nodes_busy.borrow(), "错误态不能继续显示刷新中");
        assert!(*view.nodes_failed.borrow());
        assert_eq!(view.nodes_status.borrow().as_str(), message);
        assert!(state.nodes_polled.is_some(), "失败后仍保留后台刷新期限");

        let now = Instant::now();
        state.nodes_polled = Some(now);
        state.pending_monitor = true;
        state.pump_view(&view, true, || now + NODES_POLL);
        let commands = take_commands(&state);
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Nodes(version, _, _)] if *version == revision
            ),
            "后台刷新仍按期限发起"
        );
        assert!(!*view.nodes_busy.borrow(), "后台刷新不能显示刷新中");
        assert!(*view.nodes_failed.borrow(), "后台刷新不能提前清除错误");
        assert_eq!(view.nodes_status.borrow().as_str(), message);

        state.refresh_nodes(&view);
        assert!(*view.nodes_busy.borrow());
        assert!(!*view.nodes_failed.borrow(), "重新检测时进入加载态");
        assert_eq!(view.nodes_status.borrow().as_str(), "");
        let retry = state.report_revision;
        assert!(retry > revision, "手动重试替换在途的后台查询");
        let commands = take_commands(&state);
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Nodes(version, _, _)] if *version == retry
            ),
            "后台在途不能阻碍手动重试"
        );
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Err("旧错误".into())),
        );
        assert!(*view.nodes_busy.borrow(), "旧回包不能结束新的加载态");
        assert!(!*view.nodes_failed.borrow());
        assert_eq!(view.nodes_status.borrow().as_str(), "");

        attempt(
            &mut state,
            &view,
            Reply::Nodes(retry, Err("仍不可用".into())),
        );
        assert!(!*view.nodes_busy.borrow());
        assert!(*view.nodes_failed.borrow());
        assert_eq!(view.nodes_status.borrow().as_str(), "仍不可用");
        assert!(state.nodes_polled.is_some(), "再次失败仍继续后台刷新");
    }

    #[test]
    fn background_node_refresh_recovers_from_error_without_flashing_loading() {
        let (mut state, view) = isolated();
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        let revision = state.report_revision;
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Err("中心不可用".into())),
        );
        let now = Instant::now();
        state.nodes_polled = Some(now);
        state.pending_monitor = true;
        state.pump_view(&view, true, || now + NODES_POLL);

        assert!(!*view.nodes_busy.borrow());
        assert!(*view.nodes_failed.borrow());
        attempt(
            &mut state,
            &view,
            Reply::Nodes(revision, Ok(("恢复".into(), vec![]))),
        );
        assert!(!*view.nodes_busy.borrow());
        assert!(!*view.nodes_failed.borrow());
        assert_eq!(view.nodes_status.borrow().as_str(), "");
        assert_eq!(view.summary.borrow().as_str(), "恢复");
    }

    #[test]
    fn health_reply_cannot_replace_newer_websocket_catalog_and_old_model_probe_is_invalidated() {
        let (mut state, view) = isolated();
        state.saved(&view, Ok(config()), None, false);
        state.request(&view, Query::Center);
        let probe = state.probe_revision;
        let mut newest = config();
        newest.models.push("third".into());
        attempt(
            &mut state,
            &view,
            Reply::Monitor(
                0,
                Ok(Monitor {
                    catalog_ws_revision: 7,
                    catalog_ws_online: true,
                    ..Monitor::default()
                }),
                Some(newest.clone()),
                false,
            ),
        );
        attempt(
            &mut state,
            &view,
            Reply::Center(Ok("可连接".into()), Some(config()), Some("first".into())),
        );
        assert_eq!(view.models.borrow().row_count(), 3);
        assert_eq!(view.center_test.borrow().as_str(), "可连接");
        assert!(!*view.catalog_stale.borrow());
        state.request(&view, Query::Center);
        attempt(
            &mut state,
            &view,
            Reply::Center(Err("失败".into()), None, None),
        );
        assert!(*view.catalog_stale.borrow());
        assert!(*view.center_test_failed.borrow());

        state.active = true;
        view.set_tab(4);
        state.request(&view, Query::Local);
        attempt(
            &mut state,
            &view,
            Reply::Local(probe, Ok("本机可用".into())),
        );
        assert_eq!(view.toast.borrow().as_str(), "本机可用");
        state.request(&view, Query::Local);
        let mut selected = newest;
        selected.selected_model = "second".into();
        state.saved(&view, Ok(selected), Some(SaveKind::Selection), false);
        attempt(
            &mut state,
            &view,
            Reply::Local(probe, Err("旧模型不可用".into())),
        );
        assert_eq!(view.get_model().as_str(), "second");
        assert!(view.local_test.borrow().is_empty());
        assert!(!view.get_local_test_busy());

        state.request(&view, Query::Local);
        let revision = state.probe_revision;
        attempt(
            &mut state,
            &view,
            Reply::Local(revision, Err("当前模型不可用".into())),
        );
        assert!(*view.local_test_failed.borrow());
        assert_eq!(view.local_test.borrow().as_str(), "当前模型不可用");
    }

    #[test]
    fn selected_model_changing_during_probe_does_not_steal_the_result_or_staleness() {
        let (mut state, view) = isolated();
        state.saved(&view, Ok(config()), None, false);
        state.request(&view, Query::Center);
        let mut selected = config();
        selected.selected_model = "second".into();
        state.saved(&view, Ok(selected.clone()), Some(SaveKind::Selection), false);
        state.apply(&view, Reply::Center(Ok("7 个可用节点".into()), Some(selected), Some("first".into())));
        assert_eq!(view.get_model().as_str(), "second");
        assert!(view.center_test.borrow().is_empty(), "不得把 first 的节点数贴给 second");
        state.request(&view, Query::Center);
        let mut first = config();
        first.selected_model = "first".into();
        state.saved(&view, Ok(first), Some(SaveKind::Selection), false);
        state.apply(&view, Reply::Center(Err("连接失败".into()), None, None));
        assert!(*view.catalog_stale.borrow());
        assert_eq!(view.center_test.borrow().as_str(), "连接失败");
    }

    #[test]
    fn losing_local_center_clears_old_rows_and_reads_the_fixed_remote_address() {
        let (mut state, view) = isolated();
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        state.apply(&view, Reply::Monitor(state.monitor_revision,
            Ok(Monitor { center: true, summary: "本机在线".into(), ..Monitor::default() }), None, true));
        assert_eq!(view.summary.borrow().as_str(), "本机在线");
        let _ = take_commands(&state);
        state.apply(&view, Reply::Monitor(state.monitor_revision, Ok(Monitor::default()), None, false));
        assert!(view.summary.borrow().is_empty());
        assert!(matches!(take_commands(&state).as_slice(), [Command::Nodes(_, _, _)]));
    }

    #[test]
    fn remote_nodes_resume_once_after_interrupted_local_monitor() {
        let (mut state, view) = isolated();
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        let version = state.monitor_revision;
        state.apply(
            &view,
            Reply::Monitor(
                version,
                Ok(Monitor {
                    center: true,
                    summary: "本机在线".into(),
                    ..Monitor::default()
                }),
                None,
                true,
            ),
        );
        let _ = take_commands(&state);
        state.apply(
            &view,
            Reply::Monitor(version, Err("监控中断".into()), None, true),
        );
        for _ in 0..2 {
            state.apply(
                &view,
                Reply::Monitor(version, Ok(Monitor::default()), None, false),
            );
        }
        assert!(view.summary.borrow().is_empty());
        let [Command::Nodes(revision, _, _)] = &take_commands(&state)[..] else {
            panic!("普通节点应自动恢复一次远端查询");
        };
        state.apply(
            &view,
            Reply::Nodes(*revision, Ok(("远端在线".into(), Vec::new()))),
        );
        assert_eq!(view.summary.borrow().as_str(), "远端在线");
        state.apply(
            &view,
            Reply::Monitor(version, Ok(Monitor::default()), None, false),
        );
        assert!(take_commands(&state).is_empty());
        assert!(state.poll_deadlines(&view, Instant::now())[0].is_some());
    }

    #[test]
    fn switching_tabs_cancels_the_previous_nodes_query() {
        let (mut state, view) = isolated();
        state.active = true;
        state.config = Some(config());
        view.set_tab(1);
        state.sync_tab(&view);
        let Some(Command::Nodes(_, _, cancelled)) = take_commands(&state).pop() else {
            panic!("进入节点监控时应查询远端");
        };
        view.set_tab(0);
        state.sync_tab(&view);
        assert!(cancelled.load(Ordering::Acquire));
    }

     #[test]
     fn failed_activation_keeps_sharing_off_without_stale_success_feedback() {
         let (mut state, view) = isolated();
         state.active = true;
         state.saved(&view, Ok(Config { sharing: false, ..config() }), None, true);
         state.toggle(&view);
         state.apply(&view, Reply::Shared(Err("共享后台尚未就绪".into())));
         assert!(!view.get_busy());
         assert!(!*view.sharing.borrow());
         assert_eq!(view.status.borrow().as_str(), "共享后台尚未就绪");
         assert!(view.toast.borrow().is_empty());
     }

    #[test]
    fn save_feedback_keeps_last_settings_when_saving_fails() {
        let (mut state, view) = isolated();
        state.active = true;
        state.begin_update(&view, Command::Load, "不会提交");
        assert!(take_commands(&state).is_empty());
        state.saved(&view, Ok(config()), None, false);
        view.set_tab(5);
        state.begin_update(&view, Command::Save(config(), SaveKind::Limits), "正在保存");
        state.begin_update(&view, Command::Load, "不会重复提交");
        assert_eq!(take_commands(&state).len(), 1);
        assert_eq!(view.status.borrow().as_str(), "正在保存");
        attempt(
            &mut state,
            &view,
            Reply::Config(Err("保存失败".into()), Some(SaveKind::Limits)),
        );
        assert!(!view.get_busy());
        assert!(*view.failed.borrow());
        assert_eq!(view.get_capacity().as_str(), "2");
        assert_eq!(view.status.borrow().as_str(), "保存失败");
        attempt(
            &mut state,
            &view,
            Reply::Config(Ok(config()), Some(SaveKind::Limits)),
        );
        assert_eq!(view.toast.borrow().as_str(), "共享限制已保存");
        attempt(
            &mut state,
            &view,
            Reply::Config(Ok(config()), Some(SaveKind::Models)),
        );
        assert_eq!(view.toast.borrow().as_str(), "模型列表已保存");
        view.set_tab(0);
        let mut off = config();
        off.sharing = false;
        off.daily_limit = None;
        attempt(&mut state, &view, Reply::Shared(Ok(off)));
        assert_eq!(view.toast.borrow().as_str(), "本机共享已停止");
        assert_eq!(view.daily_limit.borrow().as_str(), "不限额");
        attempt(&mut state, &view, Reply::Shared(Ok(config())));
        assert_eq!(view.toast.borrow().as_str(), "本机共享已开启");
    }

    #[test]
    fn home_node_state_prioritizes_refresh_limit_and_cooldown_over_link_state() {
        let (mut state, view) = isolated();
        state.config = Some(config());
        state.present_home(&view, "");
        assert_eq!(view.node_status.borrow().as_str(), "更新中");
        for (input, today, active, refreshing, expected) in [
            ("已连接中心", 0, 0, false, "已连接"),
            ("已接入中心", 0, 2, false, "已满载"),
            ("正在连接中心", 0, 0, false, "正在连接"),
            ("等待重连", 0, 0, false, "自动重连"),
            ("冷却 5 秒", 0, 0, false, "冷却 5 秒"),
            ("冷却 5 秒", 1_001, 2, false, "今日已达限"),
            ("冷却 5 秒", 1_001, 2, true, "刷新中"),
            ("凭据不可用", 0, 0, false, "未连接"),
        ] {
            state.monitor = Some(Monitor {
                node_status: input.into(),
                today,
                active,
                refreshing,
                incomplete: today > 1_000,
                ..Monitor::default()
            });
            state.present_home(&view, "");
            assert_eq!(view.node_status.borrow().as_str(), expected);
            assert_eq!(*view.connected.borrow(), expected == "已连接");
            if today > 1_000 {
                assert_eq!(view.remaining.borrow().as_str(), "剩余 0 Token");
                assert_eq!(view.today_note.borrow().as_str(), "统计可能不完整");
            }
            if matches!(expected, "自动重连" | "未连接") {
                assert_eq!(view.node_note.borrow().as_str(), input);
            }
        }
        state.config = Some(Config {
            sharing: false,
            daily_limit: None,
            ..config()
        });
        state.present_home(&view, "");
        assert_eq!(view.node_status.borrow().as_str(), "未开启");
        assert_eq!(view.today_note.borrow().as_str(), "开启后开始统计");
        assert_eq!(view.remaining.borrow().as_str(), "不限制每日共享量");
    }

    #[test]
    fn monitor_deadline_does_not_overlap_and_stale_monitor_cannot_change_role() {
        let (mut state, view) = isolated();
        let now = Instant::now();
        state.config = Some(config());
        state.active = true;
        state.tab = 1;
        view.set_tab(1);
        state.nodes_polled = Some(now);
        state.polled = Some(now);
        assert_eq!(state.next_deadline(&view, || now), Some(now + MONITOR_POLL));
        state.pump_view(&view, true, || now + MONITOR_POLL);
        assert!(matches!(
            take_commands(&state).as_slice(),
            [Command::Monitor(0, true)]
        ));
        state.monitor_revision = 1;
        state.pump_view(&view, true, || now + NODES_POLL);
        assert!(matches!(
            take_commands(&state).as_slice(),
            [Command::Nodes(0, _, _)]
        ));
        attempt(
            &mut state,
            &view,
            Reply::Monitor(0, Ok(Monitor::default()), None, true),
        );
        assert!(!view.get_is_center());
        assert!(!state.pending_monitor);
        state.pump_view(&view, true, || now + MONITOR_POLL + MONITOR_POLL);
        assert!(matches!(
            take_commands(&state).as_slice(),
            [Command::Monitor(1, true)]
        ));
    }
}
