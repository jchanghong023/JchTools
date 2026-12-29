//! WeLink 页与设置页共享只读状态查询，启停和密钥写入只来自显式操作。
use super::{AppWindow, Cell, ComponentHandle, Duration, PageKey, Rc};
use jchtools_ui::{WeLinkForwardingView, WeLinkKeyView};
use jchtools_welink_forwarding::{self as forwarding, Action, Phase, Status};
use slint::SharedString;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};


#[derive(Default)]
pub(super) struct Refresh {
    // 页面切换和显式操作会废弃已发出但尚未返回的读请求。
    revision: AtomicU64,
    in_flight: AtomicBool,
}

impl Refresh {
    pub(super) fn invalidate(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn begin(&self, busy: bool) -> Option<u64> {
        if busy || self.in_flight.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(self.revision.load(Ordering::Relaxed))
    }

    pub(super) fn current(&self, revision: u64) -> bool {
        self.revision.load(Ordering::Relaxed) == revision
    }

    pub(super) fn finish<T>(
        &self,
        revision: u64,
        observing: impl FnOnce() -> bool,
        result: Option<T>,
    ) -> Option<T> {
        self.in_flight.store(false, Ordering::Relaxed);
        result.filter(|_| self.current(revision) && observing())
    }
}

pub(super) trait PageContext {
    fn screen(&self) -> PageKey;
    fn visible(&self) -> bool;
    fn minimized(&self) -> bool;
    fn confirm_open(&self) -> bool;
    fn exit_paused(&self) -> bool;
    fn exit_stopping(&self) -> bool;
}

impl PageContext for AppWindow {
    fn screen(&self) -> PageKey {
        self.get_active_page()
    }
    fn visible(&self) -> bool {
        self.window().is_visible()
    }
    fn minimized(&self) -> bool {
        self.window().is_minimized()
    }
    fn confirm_open(&self) -> bool {
        self.get_confirm_kind() != 0
    }
    fn exit_paused(&self) -> bool {
        super::exit_paused()
    }
    fn exit_stopping(&self) -> bool {
        super::exit_stopping()
    }
}

pub(super) trait PageDelivery<V>: Send + 'static {
    fn post(&self, update: impl FnOnce(&V) + Send + 'static);
}

pub(super) trait PageRuntime<V>: Clone + Send + 'static {
    type Delivery: PageDelivery<V>;
    fn worker(&self, task: impl FnOnce() + Send + 'static);
    fn delivery(&self, ui: &V) -> Self::Delivery;
}

#[derive(Clone, Copy)]
pub(super) struct SlintPage;

impl PageDelivery<AppWindow> for slint::Weak<AppWindow> {
    fn post(&self, update: impl FnOnce(&AppWindow) + Send + 'static) {
        let _ = self.upgrade_in_event_loop(move |ui| update(&ui));
    }
}

impl PageRuntime<AppWindow> for SlintPage {
    type Delivery = slint::Weak<AppWindow>;

    fn worker(&self, task: impl FnOnce() + Send + 'static) {
        std::thread::spawn(task);
    }
    fn delivery(&self, ui: &AppWindow) -> Self::Delivery {
        ui.as_weak()
    }
}

pub(super) fn page_changed<P: Copy + PartialEq>(
    state: &Refresh,
    current: &Cell<Option<P>>,
    page: Option<P>,
    stop: impl FnOnce(),
    enter: impl FnOnce(),
) {
    if current.replace(page) != page {
        state.invalidate();
        stop();
        if page.is_some() {
            enter();
        }
    }
}

trait WeLinkView: PageContext {
    fn model(&self) -> &AppWindow;

    fn service(&self) -> WeLinkForwardingView {
        self.model().get_welink_view()
    }
    fn show_service(&self, status: WeLinkForwardingView) {
        self.model().set_welink_view(status);
    }
    fn key(&self) -> WeLinkKeyView {
        self.model().get_welink_key()
    }
    fn show_key(&self, key: WeLinkKeyView) {
        self.model().set_welink_key(key);
    }
    fn busy(&self) -> bool {
        !self.model().get_welink_operation().is_empty()
    }
    fn operation(&self, value: SharedString) {
        self.model().set_welink_operation(value);
    }
    fn operation_error(&self, value: SharedString) {
        self.model().set_welink_operation_error(value);
    }
    fn key_notice(&self, value: SharedString) {
        self.model().set_welink_key_notice(value);
    }
}

impl WeLinkView for AppWindow {
    fn model(&self) -> &AppWindow {
        self
    }
}

trait Backend: Clone + Send + 'static {
    fn request(&self, action: Action) -> Result<Status, String>;
    fn key_configured(&self) -> Result<bool, String>;
    fn save_key(&self, value: &str) -> Result<(), String>;
    fn clear_key(&self) -> Result<(), String>;
}

#[derive(Clone, Copy)]
struct System;

impl Backend for System {
    fn request(&self, action: Action) -> Result<Status, String> {
        forwarding::request(action)
    }
    fn key_configured(&self) -> Result<bool, String> {
        forwarding::key_configured()
    }
    fn save_key(&self, value: &str) -> Result<(), String> {
        forwarding::save_key(value)
    }
    fn clear_key(&self) -> Result<(), String> {
        forwarding::clear_key()
    }
}

fn is_observed_screen(screen: PageKey) -> bool {
    matches!(screen, PageKey::WeLinkForwarding | PageKey::Settings)
}

fn visible_screen(ui: &impl PageContext) -> Option<PageKey> {
    let screen = ui.screen();
    (is_observed_screen(screen) && ui.visible() && !ui.minimized()).then_some(screen)
}

const REMIND_AFTER: u64 = 60;
const UNCONFIRMED: &str = "未能确认操作结果，请等待后台状态更新。";

// 后台保留原始诊断；页面只解释用户能采取的操作，不透传路径、协议或系统错误。
fn advice(reason: &str) -> Option<&'static str> {
    Some(match reason {
        s if s.contains("账号或群") || s.contains("其他账号") => "请切回原账号和原群，避免发错消息。",
        s if s.contains("多个 WeLink") => "请确认 WeLink 只使用需要转发的账号。",
        s if s.contains("redomp") => "请检查当前 WeLink 账号是否已加入 redomp 群。",
        s if s.contains("历史库") || s.contains("只读连接") => "无法读取消息，请检查 WeLink 登录状态和设置中的 DB Key。",
        s if s.contains("DB Key") => "请前往「设置」检查并重新保存 WeLink DB Key。",
        s if s.contains("数据库组件") => "请检查 WeLink 客户端安装后重新启动转发。",
        s if s.contains("登录 WeLink") || s.contains("WeLink 恢复") || s.contains("会话的 WeLink") => "请启动并登录 WeLink。",
        s if s.contains("启动超时") => "启动超时，请检查 WeLink 和 GreeneTrans 后重试。",
        s if s.contains("应用数据目录不可用") || s.contains("读取 GreeneTrans 日志") =>
            "请确认当前 Windows 用户可以正常使用 GreeneTrans。",
        s if s.contains("应用数据目录与") => "请从托盘退出整个工具箱，重新打开后启动转发。",
        s if s.contains("安装") && s.contains("GreeneTrans") => "请检查 GreeneTrans 是否正确安装，再启动转发。",
        s if s.contains("GreeneTrans") && !s.contains("待发包路径") && !s.contains("待发包目录") =>
            "上传尚未确认，请检查 GreeneTrans 客户端。",
        s if s.contains("超出内网收件大小") => "消息包过大，请联系维护人员处理待发消息。",
        s if s.contains("新消息未保存") =>
            "有新消息未保存，重启转发不会自动补发。请检查磁盘空间和目录权限，并手动补发遗漏的消息。",
        s if s.contains("待发 ZIP 已丢失") || s.contains("待发记录") || s.contains("待发状态无效") =>
            "待发数据不完整，请保留本地数据并联系维护人员。",
        s if s.contains("待发") || s.contains("消息包") || s.contains("临时包")
            || s.contains("迁移用户数据") || s.contains("配置目录") =>
            "无法处理本地待发数据，请检查磁盘空间和目录权限。",
        s if s.contains("正在启动或运行") => "本机已有转发在运行，请先停止原来的转发。",
        s if s.contains("Windows 11") => "请在 Windows 11 x64 上使用转发。",
        s if s.contains("未确认停止") => "尚未确认停止，请稍后再试。",
        _ => return None,
    })
}

fn status_view(status: Result<Status, String>, previous_key_lock: bool) -> WeLinkForwardingView {
    match status {
        Ok(status) => {
            let phase = status.phase;
            let running = matches!(
                phase,
                Phase::Running | Phase::Batching | Phase::Uploading | Phase::Retrying
            );
            let label = match (phase, status.recovering_secs) {
                (Phase::Retrying, Some(_)) => "等待自动重试",
                (Phase::Retrying, None) if status.error.is_some() => "需要处理",
                _ => phase.label(),
            };
            let error = status.error.as_deref()
                .filter(|_| status.recovering_secs.is_none_or(|secs| secs >= REMIND_AFTER))
                .map(|reason| advice(reason).unwrap_or("转发异常，请查看工具箱诊断日志。"))
                .unwrap_or_default();
            WeLinkForwardingView {
                status: label.into(),
                error: error.into(),
                running,
                startable: matches!(phase, Phase::Stopped | Phase::Busy),
                stoppable: running || matches!(phase, Phase::Starting),
                key_locked: !matches!(phase, Phase::Stopped),
                pending_count: if matches!(phase, Phase::Busy) {
                    "".into()
                } else {
                    status.pending.to_string().into()
                },
                group_name: status.group_name.unwrap_or_default().into(),
                pid: status
                    .pid
                    .map_or_else(String::new, |pid| pid.to_string())
                    .into(),
                last_message: status.last_message.unwrap_or_default().into(),
                last_upload: status.last_upload.unwrap_or_default().into(),
            }
        }
        Err(error) => WeLinkForwardingView {
            status: "无法确认实际运行状态".into(),
            error: advice(&error).unwrap_or_default().into(),
            key_locked: previous_key_lock,
            ..WeLinkForwardingView::default()
        },
    }
}

#[derive(Default)]
struct Observation {
    unavailable_since: Option<std::time::Instant>,
    failed_action: Option<Action>,
}

impl Observation {
    fn apply(&mut self, ui: &impl WeLinkView, status: Result<Status, String>, now: std::time::Instant) {
        let view = match status {
            Ok(status) => {
                self.unavailable_since = None;
                if let Some(action) = self.failed_action {
                    let reached = match action {
                        Action::Start => status.phase.active() && status.phase != Phase::Stopping,
                        Action::Stop => matches!(status.phase, Phase::Stopping | Phase::Stopped),
                        Action::Status => false,
                    };
                    if reached {
                        ui.operation_error("".into());
                        self.failed_action = None;
                    } else if ui.model().get_welink_operation_error().as_str() == UNCONFIRMED {
                        ui.operation_error(if matches!(action, Action::Start) {
                            "转发尚未启动，请重新启动转发。"
                        } else {
                            "转发尚未停止，请稍后重试。"
                        }.into());
                    }
                }
                status_view(Ok(status), false)
            }
            Err(error) => {
                let mut view = status_view(Err(error), ui.service().key_locked);
                let since = self.unavailable_since.get_or_insert(now);
                if view.error.is_empty() && now.duration_since(*since).as_secs() >= REMIND_AFTER {
                    view.error = "无法获取后台状态，请从托盘退出工具箱后重新打开。".into();
                }
                view
            }
        };
        ui.show_service(view);
    }
}

#[derive(Default)]
struct WeLinkPoll {
    requests: Refresh,
    observation: std::sync::Mutex<Observation>,
}

impl WeLinkPoll {
    fn observation(&self) -> std::sync::MutexGuard<'_, Observation> {
        self.observation.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn key_view(configured: Result<bool, String>) -> WeLinkKeyView {
    match configured {
        Ok(configured) => WeLinkKeyView {
            known: true,
            configured,
            ..WeLinkKeyView::default()
        },
        Err(error) => WeLinkKeyView {
            error: error.into(),
            ..WeLinkKeyView::default()
        },
    }
}

fn refresh<V: WeLinkView>(
    ui: &V,
    state: &Arc<WeLinkPoll>,
    runtime: &impl PageRuntime<V>,
    backend: impl Backend,
) {
    let Some(screen) = visible_screen(ui) else {
        return;
    };
    let Some(revision) = state.requests.begin(ui.busy()) else {
        return;
    };
    let key = ui.key();
    let query_key = !key.known && key.error.is_empty();
    let delivery = runtime.delivery(ui);
    let state = Arc::clone(state);
    runtime.worker(move || {
        if query_key && state.requests.current(revision) {
            let key = backend.key_configured();
            let state = Arc::clone(&state);
            // 设置页的密钥状态不等待后台 IPC。
            delivery.post(move |ui| {
                if state.requests.current(revision) && visible_screen(ui) == Some(screen) {
                    ui.show_key(key_view(key));
                }
            });
        }
        let result = state.requests
            .current(revision)
            .then(|| backend.request(Action::Status));
        delivery.post(move |ui| {
            if let Some(result) =
                state.requests.finish(revision, || visible_screen(ui) == Some(screen), result)
            {
                state.observation().apply(ui, result, std::time::Instant::now());
            }
        });
    });
}

enum Command {
    Start,
    Stop,
    Save(String),
    Clear,
}

enum CommandOutput {
    Service(Status),
    Key(bool),
}

impl Command {
    fn allowed(&self, screen: PageKey, service: &WeLinkForwardingView, key: &WeLinkKeyView) -> bool {
        match self {
            Self::Start => screen == PageKey::WeLinkForwarding && service.startable && key.configured,
            Self::Stop => screen == PageKey::WeLinkForwarding && service.stoppable,
            Self::Save(value) => {
                screen == PageKey::Settings && key.known && !service.key_locked && !value.is_empty()
            }
            Self::Clear => screen == PageKey::Settings && key.configured && !service.key_locked,
        }
    }

    fn pending_text(&self) -> &'static str {
        match self {
            Self::Start => "正在请求启动转发…",
            Self::Stop => "正在请求停止转发…",
            Self::Save(_) => "正在保存 DB Key…",
            Self::Clear => "正在清除 DB Key…",
        }
    }

    fn perform(
        self,
        request: impl FnOnce(Action) -> Result<Status, String>,
        save: impl FnOnce(&str) -> Result<(), String>,
        clear: impl FnOnce() -> Result<(), String>,
    ) -> Result<CommandOutput, String> {
        match self {
            Self::Start => request(Action::Start).map(CommandOutput::Service),
            Self::Stop => request(Action::Stop).map(CommandOutput::Service),
            Self::Save(value) => save(&value).map(|()| CommandOutput::Key(true)),
            Self::Clear => clear().map(|()| CommandOutput::Key(false)),
        }
    }
}

#[derive(Default)]
struct CommandFeedback {
    service: Option<WeLinkForwardingView>,
    key: Option<WeLinkKeyView>,
    notice: Option<&'static str>,
    error: Option<String>,
}

fn command_feedback(
    current_screen: PageKey,
    requested_screen: PageKey,
    previous_key_lock: impl FnOnce() -> bool,
    result: Result<CommandOutput, String>,
) -> CommandFeedback {
    if current_screen != requested_screen {
        return CommandFeedback::default();
    }
    match result {
        Ok(CommandOutput::Service(status)) => CommandFeedback {
            service: Some(status_view(Ok(status), false)),
            ..CommandFeedback::default()
        },
        Ok(CommandOutput::Key(configured)) => CommandFeedback {
            key: Some(key_view(Ok(configured))),
            notice: Some(if configured {
                "DB Key 已保存。"
            } else {
                "DB Key 已清除。"
            }),
            ..CommandFeedback::default()
        },
        Err(error) => {
            // 请求失败不代表后台一定停止；等待下一次真实状态查询。
            let service = (requested_screen == PageKey::WeLinkForwarding)
                .then(|| status_view(Err(error.clone()), previous_key_lock()));
            CommandFeedback {
                key: service.as_ref().map(|_| WeLinkKeyView::default()),
                service,
                error: Some(if requested_screen == PageKey::WeLinkForwarding {
                    advice(&error).unwrap_or(UNCONFIRMED).into()
                } else {
                    error
                }),
                ..CommandFeedback::default()
            }
        }
    }
}

fn send_command<V: WeLinkView>(
    ui: &V,
    state: &Arc<WeLinkPoll>,
    command: Command,
    runtime: &impl PageRuntime<V>,
    backend: impl Backend,
) {
    let Some(screen) = visible_screen(ui) else {
        return;
    };
    if ui.confirm_open()
        || ui.busy()
        || ui.exit_paused()
        || ui.exit_stopping()
        || !command.allowed(screen, &ui.service(), &ui.key())
    {
        return;
    }
    state.requests.invalidate();
    let action = match command {
        Command::Start => Some(Action::Start),
        Command::Stop => Some(Action::Stop),
        _ => None,
    };
    state.observation().failed_action = None;
    ui.operation(command.pending_text().into());
    ui.operation_error("".into());
    ui.key_notice("".into());
    let delivery = runtime.delivery(ui);
    let state = Arc::clone(state);
    let follow_up = runtime.clone();
    runtime.worker(move || {
        let result = command.perform(
            |action| backend.request(action),
            |value| backend.save_key(value),
            || backend.clear_key(),
        );
        delivery.post(move |ui| {
            ui.operation("".into());
            let feedback =
                command_feedback(ui.screen(), screen, || ui.service().key_locked, result);
            if let Some(service) = feedback.service {
                ui.show_service(service);
            }
            if let Some(key) = feedback.key {
                ui.show_key(key);
            }
            if let Some(notice) = feedback.notice {
                ui.key_notice(notice.into());
            }
            if let Some(error) = feedback.error {
                state.observation().failed_action = action;
                ui.operation_error(error.into());
            }
            refresh(ui, &state, &follow_up, backend);
        });
    });
}

fn enter_page<V: WeLinkView>(
    ui: &V,
    state: &Arc<WeLinkPoll>,
    runtime: &impl PageRuntime<V>,
    backend: impl Backend,
) {
    *state.observation() = Observation::default();
    ui.show_service(WeLinkForwardingView::default());
    ui.show_key(WeLinkKeyView::default());
    ui.operation_error("".into());
    ui.key_notice("".into());
    refresh(ui, state, runtime, backend);
}

#[derive(Default)]
struct Page {
    current: Cell<Option<PageKey>>,
    refresh: Arc<WeLinkPoll>,
}

impl Page {
    fn screen_changed<V: WeLinkView>(
        &self,
        ui: &V,
        runtime: &impl PageRuntime<V>,
        backend: impl Backend,
        stop_polling: impl FnOnce(),
        start_polling: impl FnOnce(),
    ) {
        let screen = ui.screen();
        page_changed(
            &self.refresh.requests,
            &self.current,
            is_observed_screen(screen).then_some(screen),
            stop_polling,
            || {
                enter_page(ui, &self.refresh, runtime, backend);
                start_polling();
            },
        );
    }
}

pub(super) fn wire(ui: &AppWindow) -> Rc<slint::Timer> {
    forwarding_controller(ui, SlintPage, System)
}

fn forwarding_controller(
    ui: &AppWindow,
    runtime: impl PageRuntime<AppWindow>,
    backend: impl Backend,
) -> Rc<slint::Timer> {
    let page = Page::default();
    let dispatch = {
        let weak = ui.as_weak();
        let state = Arc::clone(&page.refresh);
        let runtime = runtime.clone();
        let backend = backend.clone();
        move |command| {
            if let Some(ui) = weak.upgrade() {
                send_command(&ui, &state, command, &runtime, backend.clone());
            }
        }
    };
    let start = dispatch.clone();
    ui.on_welink_start(move || start(Command::Start));
    let stop = dispatch.clone();
    ui.on_welink_stop(move || stop(Command::Stop));
    let save = dispatch.clone();
    ui.on_welink_key_save(move |value| save(Command::Save(value.to_string())));
    ui.on_welink_key_clear(move || dispatch(Command::Clear));

    let timer = Rc::new(slint::Timer::default());
    let page_changed = {
        let weak = ui.as_weak();
        let timer = Rc::downgrade(&timer);
        move || {
            let (Some(ui), Some(timer)) = (weak.upgrade(), timer.upgrade()) else {
                return;
            };
            page.screen_changed(
                &ui,
                &runtime,
                backend.clone(),
                || timer.stop(),
                || {
                    let (weak, state) = (weak.clone(), Arc::clone(&page.refresh));
                    let runtime = runtime.clone();
                    let backend = backend.clone();
                    timer.start(
                        slint::TimerMode::Repeated,
                        Duration::from_secs(1),
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                refresh(&ui, &state, &runtime, backend.clone());
                            }
                        },
                    );
                },
            );
        }
    };
    // 首帧观察器之后接线；普通启动既不查配置，也不启动刷新定时器。
    page_changed();
    ui.on_welink_visibility_changed(page_changed);
    timer
}

#[cfg(test)]
pub(super) mod page_test {
    use super::{PageDelivery, PageRuntime};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    type Worker = Box<dyn FnOnce() + Send>;
    type Update<V> = Box<dyn FnOnce(&V) + Send>;

    struct Queues<V> {
        workers: Mutex<VecDeque<Worker>>,
        updates: Mutex<VecDeque<Update<V>>>,
    }

    pub(in crate::gui) struct MemoryRuntime<V>(Arc<Queues<V>>);

    impl<V> Clone for MemoryRuntime<V> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl<V> Default for MemoryRuntime<V> {
        fn default() -> Self {
            Self(Arc::new(Queues {
                workers: Mutex::default(),
                updates: Mutex::default(),
            }))
        }
    }

    impl<V> MemoryRuntime<V> {
        pub(in crate::gui) fn run_one(&self) -> bool {
            let task = self.0.workers.lock().unwrap().pop_front();
            if let Some(task) = task {
                task();
                true
            } else {
                false
            }
        }

        pub(in crate::gui) fn display_one(&self, view: &V) -> bool {
            let task = self.0.updates.lock().unwrap().pop_front();
            if let Some(task) = task {
                task(view);
                true
            } else {
                false
            }
        }
    }

    impl<V: 'static> PageDelivery<V> for MemoryRuntime<V> {
        fn post(&self, update: impl FnOnce(&V) + Send + 'static) {
            self.0.updates.lock().unwrap().push_back(Box::new(update));
        }
    }

    impl<V: 'static> PageRuntime<V> for MemoryRuntime<V> {
        type Delivery = Self;

        fn worker(&self, task: impl FnOnce() + Send + 'static) {
            self.0.workers.lock().unwrap().push_back(Box::new(task));
        }
        fn delivery(&self, _: &V) -> Self::Delivery {
            self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::page_test::MemoryRuntime;
    use super::*;
    use std::{collections::VecDeque, sync::Mutex};

    struct View {
        model: AppWindow,
        visible: Cell<Option<bool>>,
        minimized: Cell<bool>,
        paused: Cell<bool>,
        stopping: Cell<bool>,
    }

    impl View {
        fn new(screen: PageKey) -> Self {
            let model = super::super::model_fixture::model();
            model.set_active_page(screen);
            Self {
                model,
                visible: Cell::new(Some(true)),
                minimized: Cell::default(),
                paused: Cell::default(),
                stopping: Cell::default(),
            }
        }
    }

    impl PageContext for View {
        fn screen(&self) -> PageKey {
            self.model.screen()
        }
        fn visible(&self) -> bool {
            self.visible.get().unwrap_or_else(|| self.model.visible())
        }
        fn minimized(&self) -> bool {
            self.minimized.get()
        }
        fn confirm_open(&self) -> bool {
            self.model.confirm_open()
        }
        fn exit_paused(&self) -> bool {
            self.paused.get()
        }
        fn exit_stopping(&self) -> bool {
            self.stopping.get()
        }
    }

    impl WeLinkView for View {
        fn model(&self) -> &AppWindow {
            &self.model
        }
    }

    #[derive(Default)]
    struct Requests {
        status: VecDeque<Result<Status, String>>,
        start: VecDeque<Result<Status, String>>,
        stop: VecDeque<Result<Status, String>>,
        keys: VecDeque<Result<bool, String>>,
        value: Option<String>,
    }

    impl Backend for Arc<Mutex<Requests>> {
        fn request(&self, action: Action) -> Result<Status, String> {
            let mut source = self.lock().unwrap();
            match action {
                Action::Status => source.status.pop_front().expect("意外状态请求"),
                Action::Start => source.start.pop_front().expect("意外启动请求"),
                Action::Stop => source.stop.pop_front().expect("意外停止请求"),
            }
        }
        fn key_configured(&self) -> Result<bool, String> {
            self.lock().unwrap().keys.pop_front().expect("意外密钥查询")
        }
        fn save_key(&self, value: &str) -> Result<(), String> {
            self.lock().unwrap().value = Some(value.into());
            Ok(())
        }
        fn clear_key(&self) -> Result<(), String> {
            self.lock().unwrap().value = None;
            Ok(())
        }
    }

    #[test]
    fn hidden_session_discards_previous_key_status_without_reading_or_changing_credentials() {
        let ui = crate::gui::model_fixture::model();
        let runtime = MemoryRuntime::default();
        let source = Arc::new(Mutex::new(Requests::default()));
        let _timer = forwarding_controller(&ui, runtime.clone(), source);
        assert!(!runtime.run_one(), "普通启动不得触发转发查询");
        ui.show_key(key_view(Ok(true)));
        ui.key_notice("上次保存完成".into());
        ui.set_active_page(PageKey::Settings);
        ui.invoke_welink_visibility_changed();
        assert!(!ui.key().known);
        assert!(ui.get_welink_key_notice().is_empty());
        ui.show_key(key_view(Ok(true)));
        ui.invoke_welink_key_clear();
        ui.invoke_welink_key_save("新草稿".into());
        ui.set_active_page(PageKey::WeLinkForwarding);
        ui.invoke_welink_visibility_changed();
        ui.show_service(status_view(Ok(Status::default()), false));
        ui.show_key(key_view(Ok(true)));
        ui.invoke_welink_start();
        ui.invoke_welink_stop();
        assert!(!ui.busy());
        assert!(
            !runtime.run_one(),
            "隐藏期间不得发起查询、写入密钥或启停转发"
        );
    }

    #[test]
    fn observation_publishes_key_first_and_discards_results_for_departed_page() {
        let ui = View::new(PageKey::Settings);
        let runtime = MemoryRuntime::default();
        let page = Page::default();
        let source = Arc::new(Mutex::new(Requests {
            keys: [Ok(true), Err("不可读".into())].into(),
            status: [
                Ok(Status {
                    phase: Phase::Uploading,
                    ..Status::default()
                }),
                Ok(Status {
                    phase: Phase::Running,
                    ..Status::default()
                }),
                Err("连接断开".into()),
            ]
            .into(),
            ..Requests::default()
        }));
        let transition = || page.screen_changed(&ui, &runtime, source.clone(), || {}, || {});
        transition();
        transition();
        assert!(runtime.run_one());
        assert!(!runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(ui.key().configured);
        assert!(!ui.service().running);
        assert!(runtime.display_one(&ui));
        assert_eq!(ui.service().status.as_str(), "上传中");
        refresh(&ui, &page.refresh, &runtime, source.clone());
        assert!(runtime.run_one());

        ui.model.set_active_page(PageKey::WeLinkForwarding);
        transition();
        assert!(runtime.display_one(&ui));
        assert!(!ui.service().running && !ui.key().known);
        refresh(&ui, &page.refresh, &runtime, source.clone());
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert_eq!(ui.key().error.as_str(), "不可读");
        assert!(runtime.display_one(&ui));
        assert!(ui.service().error.is_empty());
        assert_eq!(ui.service().status.as_str(), "无法确认实际运行状态");

        ui.model.set_active_page(PageKey::Organizer);
        transition();
        refresh(&ui, &page.refresh, &runtime, source);
        assert!(!runtime.run_one());
    }

    #[test]
    fn returning_to_same_page_does_not_publish_old_key_or_service_status() {
        let ui = View::new(PageKey::Settings);
        let runtime = MemoryRuntime::default();
        let page = Page::default();
        let obsolete = Arc::new(Mutex::new(Requests {
            keys: [Ok(true)].into(),
            status: [Ok(Status {
                phase: Phase::Running,
                ..Status::default()
            })]
            .into(),
            ..Requests::default()
        }));
        let current = Arc::new(Mutex::new(Requests {
            keys: [Ok(false)].into(),
            status: [Ok(Status::default())].into(),
            ..Requests::default()
        }));

        page.screen_changed(&ui, &runtime, obsolete, || {}, || {});
        assert!(runtime.run_one());

        ui.model.set_active_page(PageKey::Organizer);
        page.screen_changed(&ui, &runtime, current.clone(), || {}, || {});
        ui.model.set_active_page(PageKey::Settings);
        page.screen_changed(&ui, &runtime, current.clone(), || {}, || {});
        assert!(runtime.display_one(&ui));
        assert!(!ui.key().known, "不能从上一次访问恢复旧密钥状态");
        assert!(runtime.display_one(&ui));
        assert!(!ui.service().running, "不能从上一次访问恢复旧运行状态");

        refresh(&ui, &page.refresh, &runtime, current);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(ui.key().known && !ui.key().configured);
        assert!(runtime.display_one(&ui));
        assert!(ui.service().startable && !ui.service().key_locked);
    }

    #[test]
    fn navigating_before_worker_runs_skips_obsolete_reads_and_allows_new_page_to_refresh() {
        let ui = View::new(PageKey::Settings);
        let runtime = MemoryRuntime::default();
        let page = Page::default();
        let obsolete = Arc::new(Mutex::new(Requests::default()));
        let current = Arc::new(Mutex::new(Requests {
            keys: [Ok(true)].into(),
            status: [Ok(Status {
                phase: Phase::Running,
                ..Status::default()
            })]
            .into(),
            ..Requests::default()
        }));

        page.screen_changed(&ui, &runtime, obsolete, || {}, || {});
        ui.model.set_active_page(PageKey::WeLinkForwarding);
        page.screen_changed(&ui, &runtime, current.clone(), || {}, || {});
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(!ui.key().known && ui.service().status.is_empty());

        refresh(&ui, &page.refresh, &runtime, current);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(runtime.display_one(&ui));
        assert!(ui.key().configured && ui.service().running);
    }

    #[test]
    fn command_clears_busy_on_error_and_refreshes_without_fabricating_stopped_state() {
        let ui = View::new(PageKey::WeLinkForwarding);
        let runtime = MemoryRuntime::default();
        let state = Arc::new(WeLinkPoll::default());
        let source = Arc::new(Mutex::new(Requests {
            keys: [Ok(true)].into(),
            start: [Err("后台未确认".into())].into(),
            status: [Ok(Status {
                phase: Phase::Running,
                ..Status::default()
            })]
            .into(),
            ..Requests::default()
        }));
        ui.show_service(status_view(
            Ok(Status {
                phase: Phase::Busy,
                ..Status::default()
            }),
            false,
        ));
        ui.show_key(key_view(Ok(true)));
        let gates: [fn(&View, bool); 5] = [
            |view, gated| view.visible.set((!gated).then_some(true)),
            |view, value| view.minimized.set(value),
            |view, value| view.model.set_confirm_kind(i32::from(value)),
            |view, value| view.paused.set(value),
            |view, value| view.stopping.set(value),
        ];
        for set_gate in gates {
            set_gate(&ui, true);
            send_command(&ui, &state, Command::Start, &runtime, source.clone());
            assert!(!ui.busy());
            set_gate(&ui, false);
            assert!(!runtime.run_one());
        }
        send_command(&ui, &state, Command::Start, &runtime, source.clone());
        send_command(&ui, &state, Command::Start, &runtime, source.clone());
        refresh(&ui, &state, &runtime, source.clone());
        assert!(runtime.run_one());
        assert!(!runtime.run_one());
        assert!(ui.busy());
        runtime.display_one(&ui);
        assert!(!ui.busy() && !ui.key().known);
        assert!(ui.service().key_locked && !ui.service().startable);
        assert_eq!(ui.model.get_welink_operation_error().as_str(), "未能确认操作结果，请等待后台状态更新。");
        runtime.run_one();
        runtime.display_one(&ui);
        runtime.display_one(&ui);
        assert!(ui.service().running && ui.key().configured);
        assert!(ui.model.get_welink_operation_error().is_empty());
    }

    #[test]
    fn upload_errors_do_not_mask_an_unconfirmed_stop() {
        let ui = View::new(PageKey::WeLinkForwarding);
        let mut observation = Observation {
            failed_action: Some(Action::Stop),
            ..Observation::default()
        };
        ui.operation_error(UNCONFIRMED.into());
        let now = std::time::Instant::now();
        for seconds in [5, 60] {
            observation.apply(&ui, Ok(Status {
                phase: Phase::Retrying,
                error: Some("GreeneTrans 上传确认超时，待发包已保留".into()),
                recovering_secs: Some(seconds),
                ..Status::default()
            }), now);
            assert!(ui.service().stoppable);
            assert!(ui.model.get_welink_operation_error().contains("尚未停止"));
            assert_eq!(ui.service().error.is_empty(), seconds < 60);
        }
        observation.apply(&ui, Ok(Status {
            phase: Phase::Stopping,
            ..Status::default()
        }), now);
        assert!(ui.model.get_welink_operation_error().is_empty());
        assert_eq!(ui.service().status.as_str(), "正在停止");
        assert!(!ui.service().stoppable && !ui.service().startable);
        observation.apply(&ui, Ok(Status::default()), now);
        assert!(ui.model.get_welink_operation_error().is_empty());
        assert!(ui.service().startable);
    }

    #[test]
    fn stop_discards_a_running_snapshot_queued_before_the_operation() {
        let ui = View::new(PageKey::WeLinkForwarding);
        let runtime = MemoryRuntime::default();
        let state = Arc::new(WeLinkPoll::default());
        let running = |pid| Status {
            phase: Phase::Running,
            pid: Some(pid),
            ..Status::default()
        };
        let source = Arc::new(Mutex::new(Requests {
            status: [Ok(running(22)), Ok(Status::default())].into(),
            stop: [Ok(Status::default())].into(),
            ..Requests::default()
        }));
        ui.show_service(status_view(Ok(running(11)), false));
        ui.show_key(key_view(Ok(true)));

        refresh(&ui, &state, &runtime, source.clone());
        assert!(runtime.run_one());
        send_command(&ui, &state, Command::Stop, &runtime, source);
        assert!(runtime.display_one(&ui));
        assert_eq!(ui.service().pid.as_str(), "11");
        assert!(ui.busy() && ui.service().running);

        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(!ui.busy() && !ui.service().running);
        assert!(ui.service().pid.is_empty());
        assert!(ui.service().startable && !ui.service().key_locked);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
    }

    #[test]
    fn minimizing_discards_in_flight_results_and_restoring_allows_fresh_data() {
        let ui = View::new(PageKey::Settings);
        let runtime = MemoryRuntime::default();
        let state = Arc::new(WeLinkPoll::default());
        let source = Arc::new(Mutex::new(Requests {
            keys: [Ok(true), Ok(false)].into(),
            status: [
                Err("过期错误".into()),
                Err("后台不可达".into()),
                Ok(Status::default()),
            ]
            .into(),
            ..Requests::default()
        }));
        ui.show_service(status_view(
            Ok(Status {
                phase: Phase::Running,
                ..Status::default()
            }),
            false,
        ));

        refresh(&ui, &state, &runtime, source.clone());
        assert!(runtime.run_one());
        ui.minimized.set(true);
        assert!(runtime.display_one(&ui));
        assert!(runtime.display_one(&ui));
        assert!(!ui.key().known && ui.service().error.is_empty());
        assert!(ui.service().running);

        refresh(&ui, &state, &runtime, source.clone());
        assert!(!runtime.run_one());

        ui.minimized.set(false);
        refresh(&ui, &state, &runtime, source.clone());
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(runtime.display_one(&ui));
        assert!(ui.key().known && !ui.key().configured);
        assert!(ui.service().error.is_empty());
        assert_eq!(ui.service().status.as_str(), "无法确认实际运行状态");
        assert!(ui.service().key_locked && !ui.service().startable);

        refresh(&ui, &state, &runtime, source);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&ui));
        assert!(ui.service().error.is_empty());
        assert!(ui.service().startable && !ui.service().key_locked);
    }

    #[test]
    fn settings_write_updates_notice_without_leaking_it_to_another_page() {
        let ui = View::new(PageKey::Settings);
        let runtime = MemoryRuntime::default();
        let state = Arc::new(WeLinkPoll::default());
        let source = Arc::new(Mutex::new(Requests {
            status: [Ok(Status::default())].into(),
            ..Requests::default()
        }));
        ui.show_service(status_view(Ok(Status::default()), false));
        ui.show_key(key_view(Ok(false)));
        send_command(
            &ui,
            &state,
            Command::Save("本地测试值".into()),
            &runtime,
            source.clone(),
        );
        runtime.run_one();
        runtime.display_one(&ui);
        assert_eq!(ui.model.get_welink_key_notice().as_str(), "DB Key 已保存。");
        assert!(ui.key().configured);
        runtime.run_one();
        runtime.display_one(&ui);

        send_command(&ui, &state, Command::Clear, &runtime, source.clone());
        ui.model.set_active_page(PageKey::Organizer);
        runtime.run_one();
        runtime.display_one(&ui);
        assert!(source.lock().unwrap().value.is_none());
        assert!(!ui.busy() && ui.model.get_welink_key_notice().is_empty());
        assert!(!runtime.run_one());
    }

    #[test]
    fn service_states_expose_only_supported_operations() {
        let configured = key_view(Ok(true));
        for (phase, label, running, allows_start, allows_stop, locked) in [
            (Phase::Stopped, "未运行", false, true, false, false),
            (Phase::Starting, "正在启动", false, false, true, true),
            (Phase::Running, "运行中", true, false, true, true),
            (Phase::Batching, "合并中", true, false, true, true),
            (Phase::Uploading, "上传中", true, false, true, true),
            (Phase::Retrying, "等待重试", true, false, true, true),
            (Phase::Stopping, "正在停止", false, false, false, true),
            (Phase::Busy, "本机已占用", false, true, false, true),
        ] {
            let view = status_view(
                Ok(Status {
                    phase,
                    pending: 7,
                    ..Status::default()
                }),
                false,
            );
            assert_eq!(view.status.as_str(), label);
            assert_eq!((view.running, view.key_locked), (running, locked));
            assert_eq!(
                view.pending_count.as_str(),
                if phase == Phase::Busy { "" } else { "7" }
            );
            assert_eq!(
                Command::Start.allowed(PageKey::WeLinkForwarding, &view, &configured),
                allows_start
            );
            assert_eq!(
                Command::Stop.allowed(PageKey::WeLinkForwarding, &view, &configured),
                allows_stop
            );
            assert_eq!(
                Command::Save("新值".into()).allowed(PageKey::Settings, &view, &configured),
                !locked
            );
            assert_eq!(
                Command::Clear.allowed(PageKey::Settings, &view, &configured),
                !locked
            );
            assert!(!Command::Start.allowed(PageKey::Settings, &view, &configured));
            assert!(!Command::Stop.allowed(PageKey::Settings, &view, &configured));
            assert!(!Command::Save("新值".into()).allowed(PageKey::WeLinkForwarding, &view, &configured));
            assert!(!Command::Clear.allowed(PageKey::WeLinkForwarding, &view, &configured));
        }
    }

    #[test]
    fn key_reads_distinguish_failed_missing_and_configured() {
        let service = status_view(Ok(Status::default()), false);
        let failed = key_view(Err("无法读取".into()));
        let empty = key_view(Ok(false));
        let configured = key_view(Ok(true));
        assert_eq!(failed.error.as_str(), "无法读取");
        assert!(!failed.known && !failed.configured);
        assert!(empty.known && !empty.configured);
        assert!(!Command::Start.allowed(PageKey::WeLinkForwarding, &service, &empty));
        assert!(!Command::Save("新值".into()).allowed(PageKey::Settings, &service, &failed));
        assert!(Command::Save("新值".into()).allowed(PageKey::Settings, &service, &empty));
        assert!(!Command::Save(String::new()).allowed(PageKey::Settings, &service, &configured));
        assert!(!Command::Clear.allowed(PageKey::Settings, &service, &empty));
    }

    #[test]
    fn refresh_ignores_invalidated_and_hidden_page_results_without_blocking_next_read() {
        let state = Refresh::default();
        assert!(!is_observed_screen(PageKey::Organizer));
        assert!(is_observed_screen(PageKey::WeLinkForwarding) && is_observed_screen(PageKey::Settings));
        assert_eq!(state.begin(true), None);
        let old = state.begin(false).unwrap();
        assert_eq!(state.begin(false), None);
        state.invalidate();
        assert!(!state.current(old));
        assert_eq!(state.finish(old, || unreachable!(), Some("旧页面")), None);

        let next = state.begin(false).unwrap();
        assert_eq!(state.finish(next, || false, Some("隐藏页面")), None);
        let now = state.begin(false).unwrap();
        assert_eq!(
            state.finish(now, || true, Some("当前页面")),
            Some("当前页面")
        );
    }

    #[test]
    fn transient_upload_has_a_grace_period_but_account_and_storage_do_not() {
        let view = |secs, error: &str| status_view(Ok(Status {
            phase: Phase::Retrying,
            pending: 2,
            error: Some(error.into()),
            recovering_secs: secs,
            ..Status::default()
        }), false);
        let reason = "GreeneTrans 服务端拒绝本批上传（FTP 550），待发包已保留";
        let waiting = view(Some(59), reason);
        assert!(waiting.error.is_empty() && waiting.stoppable);
        assert!(waiting.status.contains("自动重试"));
        let persistent = view(Some(60), reason);
        assert!(persistent.error.contains("GreeneTrans") && !persistent.error.contains("550"));
        let mismatch = view(None, "WeLink 账号或群已变更，等待原账号和群恢复");
        assert!(mismatch.error.contains("原账号"));
        assert!(!mismatch.status.contains("重试"));
        for reason in [
            "无法持久保存 WeLink 待发状态，请检查磁盘空间和权限",
            "无法创建 WeLink 临时包",
            "无法保存 WeLink 待发 ZIP",
        ] {
            let hint = view(None, reason).error;
            assert!(hint.contains("磁盘空间") && hint.contains("目录权限"));
        }
    }

    #[test]
    fn stopped_with_unsaved_messages_explains_that_restart_will_not_backfill() {
        let view = status_view(Ok(Status {
            error: Some("有新消息未保存，停止后不会自动补发".into()),
            ..Status::default()
        }), false);
        assert!(view.startable);
        assert!(view.error.contains("未保存") && view.error.contains("不会自动补发"));
    }

    #[test]
    fn lost_contact_is_timed_until_reliable_status_and_does_not_replay_a_command() {
        let ui = View::new(PageKey::WeLinkForwarding);
        ui.show_service(status_view(Ok(Status {
            phase: Phase::Running,
            ..Status::default()
        }), false));
        let mut observation = Observation::default();
        let now = std::time::Instant::now();
        let lost = || Err("退出通信失败：系统路径".into());
        observation.apply(&ui, lost(), now);
        assert!(ui.service().error.is_empty() && !ui.service().startable && ui.service().key_locked);
        observation.apply(&ui, lost(), now + Duration::from_secs(60));
        assert!(ui.service().error.contains("后台") && !ui.service().error.contains("系统路径"));
        observation.apply(&ui, Ok(Status::default()), now + Duration::from_secs(61));
        assert!(ui.service().error.is_empty() && ui.service().startable);
        observation.apply(&ui, lost(), now + Duration::from_secs(62));
        assert!(ui.service().error.is_empty());
    }

    #[test]
    fn backend_results_preserve_actual_service_state_and_key_lock() {
        let pending = Command::Start.pending_text();
        assert_eq!(pending, "正在请求启动转发…");
        let result = Command::Start.perform(
            |action| {
                assert!(matches!(action, Action::Start));
                Ok(Status {
                    phase: Phase::Starting,
                    pid: Some(1234),
                    group_name: Some("研发群".into()),
                    last_message: Some("刚收到".into()),
                    last_upload: Some("先前已上传".into()),
                    error: Some("已重试".into()),
                    ..Status::default()
                })
            },
            |_| unreachable!(),
            || unreachable!(),
        );
        let start = command_feedback(PageKey::WeLinkForwarding, PageKey::WeLinkForwarding, || unreachable!(), result)
            .service
            .unwrap();
        assert!(start.key_locked && start.stoppable && !start.running);
        assert_eq!(start.pid.as_str(), "1234");
        assert_eq!(start.group_name.as_str(), "研发群");
        assert_eq!(start.last_message.as_str(), "刚收到");
        assert_eq!(start.last_upload.as_str(), "先前已上传");
        assert_eq!(start.error.as_str(), "转发异常，请查看工具箱诊断日志。");

        let command = Command::Stop;
        assert_eq!(command.pending_text(), "正在请求停止转发…");
        let result = command.perform(
            |action| {
                assert!(matches!(action, Action::Stop));
                Err("无响应".into())
            },
            |_| unreachable!(),
            || unreachable!(),
        );
        let failed = command_feedback(PageKey::WeLinkForwarding, PageKey::WeLinkForwarding, || start.key_locked, result);
        let service = failed.service.unwrap();
        assert!(service.key_locked && !service.startable);
        assert_eq!(service.status.as_str(), "无法确认实际运行状态");
        assert_eq!(failed.error.as_deref(), Some("未能确认操作结果，请等待后台状态更新。"));
        assert!(!failed.key.unwrap().known);
    }

    #[test]
    fn key_write_feedback_is_scoped_to_the_settings_page() {
        let mut stored = None;
        let save = Command::Save("测试密钥".into());
        assert_eq!(save.pending_text(), "正在保存 DB Key…");
        let result = save.perform(
            |_| unreachable!(),
            |text| {
                stored = Some(text.to_owned());
                Ok(())
            },
            || unreachable!(),
        );
        let feedback = command_feedback(PageKey::Settings, PageKey::Settings, || unreachable!(), result);
        assert_eq!(feedback.notice, Some("DB Key 已保存。"));
        assert!(feedback.key.unwrap().configured);

        assert_eq!(Command::Clear.pending_text(), "正在清除 DB Key…");
        let result = Command::Clear.perform(
            |_| unreachable!(),
            |_| unreachable!(),
            || {
                assert_eq!(stored.take().as_deref(), Some("测试密钥"));
                Ok(())
            },
        );
        let feedback = command_feedback(PageKey::Settings, PageKey::Settings, || unreachable!(), result);
        assert_eq!(feedback.notice, Some("DB Key 已清除。"));
        assert!(!feedback.key.unwrap().configured);
        let obsolete = command_feedback(
            PageKey::WeLinkForwarding,
            PageKey::Settings,
            || unreachable!(),
            Ok(CommandOutput::Key(false)),
        );
        assert!(obsolete.key.is_none() && obsolete.notice.is_none());
        let failed = command_feedback(
            PageKey::Settings,
            PageKey::Settings,
            || unreachable!(),
            Err("文件不可写".into()),
        );
        assert!(failed.key.is_none() && failed.service.is_none());
        assert_eq!(failed.error.as_deref(), Some("文件不可写"));
    }
}
