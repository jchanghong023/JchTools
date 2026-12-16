//! 模型共享页面：已保存的接入配置、独立查询及本机管理。
use super::{
    mpsc, wake_event_loop, AppWindow, ComponentHandle, Duration, Instant, Rc, RefCell,
    SharedString, VecModel,
};
use jchtools_codeagent::sharing::{self, Config, Monitor, Snapshot};
use jchtools_ui::CodeAgentSharing;
use slint::{Model, ModelRc};

type GuiResult<T> = Result<T, String>;
const PAGE_SIZE: usize = 5;
const NODES_POLL: Duration = Duration::from_secs(2);
const MONITOR_POLL: Duration = Duration::from_secs(1);
type NodeReport = (String, Vec<sharing::NodeRow>);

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
    Monitor(u64),
    Save(Config, SaveKind),
    Share(Config),
    Query(Query, u64, Config),
}

enum Reply {
    Accounts(u64, GuiResult<accounts::Response>),
    Config(GuiResult<Config>, Option<SaveKind>),
    Shared(GuiResult<Config>),
    Monitor(u64, GuiResult<Monitor>),
    Nodes(u64, GuiResult<NodeReport>),
    Usage(u64, GuiResult<Snapshot>),
    Test(Query, u64, GuiResult<String>),
}

fn execute(command: Command) -> Reply {
    match command {
        Command::Accounts(version, job) => Reply::Accounts(version, job.execute()),
        Command::Load => Reply::Config(sharing::load(), None),
        Command::Monitor(version) => Reply::Monitor(version, sharing::monitor()),
        Command::Save(mut config, kind) => Reply::Config(
            config
                .validate()
                .and_then(|()| sharing::save(&config))
                .map(|()| config),
            Some(kind),
        ),
        Command::Share(config) => Reply::Shared(sharing::save(&config).map(|()| config)),
        Command::Query(Query::Nodes, version, config) => {
            Reply::Nodes(version, sharing::node_report(&config))
        }
        Command::Query(Query::Usage, version, config) => {
            Reply::Usage(version, sharing::usage(&config))
        }
        Command::Query(query @ Query::Center, version, config) => {
            Reply::Test(query, version, sharing::test_center(&config))
        }
        Command::Query(query @ Query::Local, version, config) => {
            Reply::Test(query, version, sharing::test_local(&config))
        }
    }
}

pub(super) struct SharingUi {
    sender: mpsc::Sender<Reply>,
    receiver: mpsc::Receiver<Reply>,
    #[cfg(test)]
    test_commands: Option<mpsc::Sender<Command>>,
    active: bool,
    config: Option<Config>,
    tab: i32,
    nodes_polled: Option<Instant>,
    remote: Option<NodeReport>,
    report_revision: u64,
    probe_revision: u64,
    monitor_revision: u64,
    pending_monitor: bool,
    polled: Option<Instant>,
    monitor: Option<Monitor>,
    trial: Option<trial::Active>,
    accounts: accounts::Page,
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
            test_commands: None,
            active: false,
            config: None,
            tab: 0,
            nodes_polled: None,
            report_revision: 0,
            remote: None,
            probe_revision: 0,
            monitor_revision: 0,
            pending_monitor: false,
            polled: None,
            monitor: None,
            trial: None,
            accounts: accounts::Page::default(),
            usage: None,
            page: 0,
        }
    }
}

impl SharingUi {
    fn send(&self, command: Command) {
        #[cfg(test)]
        if let Some(commands) = &self.test_commands {
            let _ = commands.send(command);
            return;
        }
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            if sender.send(execute(command)).is_ok() {
                wake_event_loop();
            }
        });
    }

    fn load(&self, view: &CodeAgentSharing<'_>) {
        if !view.get_busy() {
            view.set_busy(true);
            set_status(view, "正在读取模型共享设置…", false);
            self.send(Command::Load);
        }
    }

    fn begin_update(&mut self, view: &CodeAgentSharing<'_>, command: Command, note: &str) {
        if !view.get_ready() || view.get_busy() {
            return;
        }
        self.monitor_revision += 1;
        view.set_busy(true);
        set_status(view, note, false);
        self.send(command);
    }

    fn request(&mut self, view: &CodeAgentSharing<'_>, query: Query) {
        let Some(config) = self.config.as_ref() else {
            return;
        };
        let version = match query {
            Query::Nodes if self.tab == 1 && !view.get_nodes_busy() => {
                if let Some(m) = &self.monitor {
                    if m.center || !m.center_status.is_empty() {
                        Self::show_local_nodes(view, m);
                        return;
                    }
                }
                self.nodes_polled = Some(Instant::now());
                view.set_nodes_busy(true);
                self.report_revision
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
                self.report_revision
            }
            Query::Center if !view.get_center_test_busy() => {
                view.set_center_test_busy(true);
                view.set_center_test_failed(false);
                view.set_center_test("".into());
                self.probe_revision
            }
            Query::Local if !view.get_local_test_busy() => {
                view.set_local_test_busy(true);
                view.set_local_test_failed(false);
                view.set_local_test("正在测试本机 CodeAgent…".into());
                self.probe_revision
            }
            _ => return,
        };
        let mut config = config.clone();
        if matches!(query, Query::Center | Query::Local) && !config.selected_model.is_empty() {
            config.model.clone_from(&config.selected_model);
        }
        self.send(Command::Query(query, version, config));
    }

    fn saved(
        &mut self,
        view: &CodeAgentSharing<'_>,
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
        if !toggle {
            let old = view.get_model();
            editor::present(view, &config, kind);
            if old != view.get_model() {
                self.probe_revision += 1;
                view.set_center_test_busy(false);
                view.set_local_test_busy(false);
                view.set_center_test("".into());
                view.set_local_test("".into());
                view.set_center_test_failed(false);
                view.set_local_test_failed(false);
            }
        }
        view.set_base_url(config.base_url().into());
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

    fn present_home(&self, view: &CodeAgentSharing<'_>, error: &str) {
        let Some(config) = &self.config else {
            return;
        };
        view.set_center_running(self.monitor.as_ref().is_some_and(|m| m.center));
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
                "今日贡献"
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

    fn show_local_nodes(view: &CodeAgentSharing<'_>, m: &Monitor) {
        if m.center {
            show_nodes(view, &m.nodes, &m.summary);
        } else {
            nodes_error(view, &m.center_status);
        }
    }

    fn apply(&mut self, view: &CodeAgentSharing<'_>, reply: Reply) {
        match reply {
            Reply::Accounts(version, result)
                if version == self.report_revision && self.tab == 3 =>
            {
                self.accounts.receive(view, result);
            }
            Reply::Config(result, kind) => self.saved(view, result, kind, false),
            Reply::Shared(result) => self.saved(view, result, None, true),
            Reply::Monitor(version, result) => {
                self.pending_monitor = false;
                if version != self.monitor_revision {
                    return;
                }
                match result {
                    Ok(m) => {
                        if self.tab == 1 && (m.center || !m.center_status.is_empty()) {
                            if view.get_nodes_busy() {
                                self.report_revision += 1;
                                view.set_nodes_busy(false);
                            }
                            self.remote = None;
                            self.nodes_polled = None;
                            Self::show_local_nodes(view, &m);
                        }
                        self.monitor = Some(m);
                        self.present_home(view, "");
                    }
                    Err(err) => {
                        if self.tab == 1 && self.monitor.as_ref().is_some_and(|m| m.center) {
                            nodes_error(view, &err);
                        }
                        self.monitor = None;
                        self.present_home(view, &err);
                    }
                }
            }
            Reply::Nodes(version, result) if version == self.report_revision => {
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
                        show_nodes(view, &rows, &summary);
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
            Reply::Test(query, version, result) if version == self.probe_revision => {
                let failed = result.is_err();
                let text: SharedString = result.unwrap_or_else(|e| e).into();
                if matches!(query, Query::Local) {
                    view.set_local_test_busy(false);
                    view.set_local_test_failed(failed);
                    if self.active && !failed && matches!(view.get_tab(), 0 | 4) {
                        view.set_toast(text.clone());
                    }
                    view.set_local_test(text);
                } else {
                    view.set_center_test_busy(false);
                    view.set_center_test_failed(failed);
                    view.set_center_test(text);
                }
            }
            _ => {} // 旧页签和旧模型的迟到响应不能覆盖当前结果。
        }
    }

    #[cfg(test)]
    pub(super) fn suppress_worker(&mut self) {
        self.test_commands = Some(mpsc::channel().0);
    }

    fn poll_deadlines(&self, view: &CodeAgentSharing<'_>, now: Instant) -> [Option<Instant>; 2] {
        if !self.active || self.config.is_none() {
            return [None, None];
        }
        [
            self.nodes_polled
                .filter(|_| self.tab == 1 && !view.get_nodes_busy())
                .map(|last| last + NODES_POLL),
            (!view.get_busy() && !self.pending_monitor)
                .then(|| self.polled.map_or(now, |last| last + MONITOR_POLL)),
        ]
    }

    pub(super) fn next_poll(&self, ui: &AppWindow) -> Option<Instant> {
        if !self.active {
            return None;
        }
        let view = ui.global();
        let now = Instant::now();
        self.poll_deadlines(&view, now)
            .into_iter()
            .flatten()
            .chain(
                self.trial
                    .as_ref()
                    .and_then(|run| run.next_refresh(&view, now)),
            )
            .min()
    }

    fn sync_tab(&mut self, view: &CodeAgentSharing<'_>) {
        let tab = view.get_tab();
        if self.tab == tab || self.config.is_none() {
            return;
        }
        if self.tab == 3 {
            self.accounts.reset(view);
        }
        self.tab = tab;
        self.report_revision += 1;
        self.remote = None;
        self.nodes_polled = None;
        view.set_nodes_busy(false);
        view.set_usage_busy(false);
        if tab == 1 {
            view.set_nodes_status("".into());
            view.set_nodes_failed(false);
            view.set_nodes_at("".into());
            present_nodes(view, &[], "");
            self.request(view, Query::Nodes);
        } else if tab == 2 {
            self.request(view, Query::Usage);
        } else if tab == 3 {
            accounts::start(view, self, accounts::Job::Load);
        }
    }

    pub(super) fn pump(&mut self, ui: &AppWindow) {
        let view = ui.global::<CodeAgentSharing<'_>>();
        self.refresh_trial(&view);
        let active = ui.get_active_tool_id() == "codeagent";
        if active != self.active {
            self.active = active;
            if active && self.config.is_none() {
                self.load(&view);
            } else if !active {
                view.set_tab(0);
                view.set_toast("".into());
            }
        }
        // 先推进页签代际以丢弃旧回包；如果本轮才读到配置，同轮补发当前页签的查询。
        let configured = self.config.is_some();
        self.sync_tab(&view);
        while let Ok(reply) = self.receiver.try_recv() {
            self.apply(&view, reply);
        }
        if !configured {
            self.sync_tab(&view);
        }
        let now = Instant::now();
        let [nodes_due, monitor_due] = self.poll_deadlines(&view, now);
        if nodes_due.is_some_and(|due| due <= now) {
            self.request(&view, Query::Nodes);
        }
        if monitor_due.is_some_and(|due| due <= now) {
            self.polled = Some(now);
            self.pending_monitor = true;
            self.send(Command::Monitor(self.monitor_revision));
        }
    }
}

fn nodes_error(view: &CodeAgentSharing<'_>, message: &str) {
    present_nodes(view, &[], "");
    view.set_nodes_failed(true);
    view.set_nodes_status(message.into());
}
fn show_nodes(view: &CodeAgentSharing<'_>, rows: &[sharing::NodeRow], summary: &str) {
    present_nodes(view, rows, summary);
    view.set_nodes_failed(false);
    view.set_nodes_status("".into());
    view.set_nodes_at(chrono::Local::now().format("%H:%M:%S").to_string().into());
}
fn set_status(view: &CodeAgentSharing<'_>, text: &str, failed: bool) {
    view.set_status(text.into());
    view.set_failed(failed);
}

fn model_of<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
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
            if ui.get_confirm_kind() == 0 && ui.get_active_tool_id() == "codeagent" {
                let mut state = state.borrow_mut();
                if !state.close_after {
                    action(ui.global(), &mut state.codeagent_sharing, arg);
                }
            }
        }
    }
}

pub(super) fn wire_sharing(ui: &AppWindow, state: &Rc<RefCell<super::State>>) {
    editor::wire(ui, state);
    accounts::wire(ui, state);
    trial::wire(ui, state);
    bind!(ui, state, on_retry_load, |view, sharing| {
        sharing.load(&view);
    });
    bind!(ui, state, on_toggle_sharing, |view, sharing| {
        if let Some(mut config) = sharing.config.clone() {
            config.sharing = !config.sharing;
            sharing.begin_update(&view, Command::Share(config), "正在更新共享状态…");
        }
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
        if sharing
            .monitor
            .as_ref()
            .is_some_and(|m| m.center || !m.center_status.is_empty())
        {
            sharing.polled = None;
        } else {
            sharing.request(&view, Query::Nodes);
        }
    });
    bind!(
        ui,
        state,
        on_select_node_range,
        |view, sharing, range: i32| {
            view.set_node_range(range.clamp(0, 2));
            if let Some((summary, rows)) = &sharing.remote {
                present_nodes(&view, rows, summary);
            } else if let Some(m) = &sharing.monitor {
                if m.center {
                    present_nodes(&view, &m.nodes, &m.summary);
                }
            }
        }
    );
    bind!(ui, state, on_select_range, |view, sharing, range: i32| {
        if range == view.get_range() || !(0..=2).contains(&range) {
            return;
        }
        view.set_range(range);
        sharing.page = 0;
        sharing.present_usage(&view);
    });
    bind!(ui, state, on_view_usage, |view, sharing, contribution| {
        if contribution == view.get_contribution() {
            return;
        }
        view.set_contribution(contribution);
        sharing.page = 0;
        sharing.present_usage(&view);
    });
    bind!(ui, state, on_page_usage, |view, sharing, step| {
        sharing.page = sharing.page.saturating_add_signed(step as isize);
        sharing.present_usage(&view);
    });
}

#[cfg(test)]
#[path = "tests_codeagent_sharing.rs"]
mod tests;
