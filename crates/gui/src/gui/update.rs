#[cfg(not(windows))]
use super::gui_activity_in_flight;
use super::{AppWindow, ComponentHandle, PageKey, Rc, RefCell, State};
use jchtools_assets::app_update::{self, Status};
#[cfg(any(test, not(windows)))]
use jchtools_ui::{ClipBridge, CodeAgentSharing, Meeting};
use jchtools_ui::UpdateView;
use std::{
    rc::Weak,
    sync::{mpsc, Arc},
    time::Duration,
};

fn update_view(status: Status) -> UpdateView {
    let mut view = UpdateView {
        progress: -1.0,
        ..UpdateView::default()
    };
    view.message = match status {
        Status::Idle => "检查是否有可下载的正式版。".into(),
        Status::Checking => {
            view.working = true;
            "正在检查正式版更新…".into()
        }
        Status::Downloading(received, total) => {
            view.working = true;
            let percent = (u128::from(received.min(total)) * 100)
                .checked_div(u128::from(total))
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or_default();
            view.progress = f32::from(percent) / 100.0;
            format!("正在下载正式版 · {percent}%").into()
        }
        Status::Ready(version) => {
            let message = format!("版本 {version} 已下载并验证。安装只在所有任务空闲时开始；安装器确认接管后，工具箱才会关闭。");
            view.version = version.into();
            message.into()
        }
        Status::Failed(error) => {
            view.failed = true;
            format!("更新未完成：{error}").into()
        }
        Status::Current => "当前已是最新正式版。".into(),
        Status::Installing => {
            view.working = true;
            "正在等待安装交接或结果确认。在确认前请勿重复运行安装程序。".into()
        }
    };
    view
}

fn about_visible(ui: &AppWindow) -> bool {
    ui.get_active_page() == PageKey::About
}

fn present(ui: &AppWindow, status: Status) {
    let view = update_view(status);
    // 手动检查和轮询都会更新页面。两次轮询之间可能已显示过「检查中」，
    // 因此只能对照页面当前内容去重，不能跳过和上次轮询相同的结果。
    if ui.get_update_view() != view {
        ui.set_update_view(view);
    }
}

fn poll_updates(
    mut read: impl FnMut() -> Option<Status>,
    mut publish: impl FnMut(Status) -> bool,
    mut wait: impl FnMut(Duration) -> bool,
) {
    while let Some(status) = read() {
        let interval = if matches!(status, Status::Checking | Status::Downloading(..)) {
            Duration::from_millis(400)
        } else {
            Duration::from_secs(2)
        };
        if !publish(status) || !wait(interval) {
            break;
        }
    }
}

fn poll_while_visible(
    stopped: &mpsc::Receiver<()>,
    mut read: impl FnMut() -> Status,
    publish: impl FnMut(Status) -> bool,
    wait: impl FnMut(Duration) -> bool,
) {
    poll_updates(
        || match stopped.try_recv() {
            Err(mpsc::TryRecvError::Empty) => Some(read()),
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => None,
        },
        publish,
        wait,
    );
}

fn wait_for_watch(stopped: &mpsc::Receiver<()>, interval: Duration) -> bool {
    stopped.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout)
}

fn present_watch_result(ui: &AppWindow, life: &std::sync::Weak<()>, status: Status) {
    if life.strong_count() != 0 && about_visible(ui) {
        present(ui, status);
    }
}

fn set_watch_visibility(
    ui: &AppWindow,
    current: &mut Option<(Arc<()>, mpsc::Sender<()>)>,
    visible: bool,
    start: impl FnOnce(&Arc<()>) -> std::io::Result<mpsc::Sender<()>>,
) {
    if !visible {
        *current = None;
    } else if current.is_none() {
        let life = Arc::new(());
        match start(&life) {
            Ok(stop) => *current = Some((life, stop)),
            Err(error) => present(ui, Status::Failed(format!("无法读取更新状态：{error}"))),
        }
    }
}

fn request_check(ui: &AppWindow, paused: bool, launch: impl FnOnce() -> std::io::Result<()>) {
    if paused
        || !about_visible(ui)
        || ui.get_confirm_kind() != 0
        || ui.get_update_view().working
        || ui.get_update_check_pending()
        || ui.get_update_handoff()
    {
        return;
    }
    ui.set_update_error("".into());
    ui.set_update_check_pending(true);
    if let Err(error) = launch() {
        ui.set_update_check_pending(false);
        ui.set_update_error(format!("无法开始检查：{error}").into());
    }
}

fn check_finished(ui: &AppWindow, result: Result<Status, String>) {
    ui.set_update_check_pending(false);
    match result {
        Ok(status) => present(ui, status),
        Err(error) => ui.set_update_error(format!("无法检查更新：{error}").into()),
    }
}

fn manual_check() -> Result<Status, String> {
    #[cfg(windows)]
    if super::snap_ocr::snap_update_request("check-updates")?.is_some() {
        return Ok(app_update::status());
    }
    Ok(app_update::check())
}

pub(super) fn start_snap_background<T>(start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    #[cfg(windows)]
    if jchtools_foundation::app_exit::exiting()? {
        return Err("正在退出或交接安装，暂不启动后台".into());
    }
    start()
}

#[cfg(windows)]
type NativeAccepted = app_update::AcceptedUpdate;
#[cfg(not(windows))]
type NativeAccepted = ();

fn start_installer(version: &str) -> Result<NativeAccepted, String> {
    #[cfg(windows)]
    return app_update::install(version, super::app_exit::approve_update, |path, _autostart| {
        if jchtools_foundation::app_exit::exiting()? {
            return Err("已有更新或退出决定，未恢复后台".into());
        }
        jchtools_xberg::xberg_runtime::background_allowed()?;
        super::snap_supervisor_ensure()?;
        let path = path.to_str().ok_or("恢复凭据路径无效")?;
        jchtools_foundation::app_exit::ControlEndpoint::Background
            .activate(&format!("recover:{path}")).map(drop)
    });
    #[cfg(not(windows))]
    app_update::install(version, || Ok(()), |_, _| Ok(()))
}

#[cfg(not(windows))]
fn can_close(ui: &AppWindow, state: &State, clipboard_sending: bool) -> bool {
    let meeting = ui.global::<Meeting<'_>>();
    let clipboard = ui.global::<ClipBridge<'_>>();
    !(gui_activity_in_flight(ui)
        || ui.global::<CodeAgentSharing<'_>>().get_trial_active()
        || meeting.get_pending()
        || meeting.get_saving()
        || clipboard_sending
        || clipboard.get_preparing()
        || !clipboard.get_can_test()
        || ui.get_confirm_kind() != 0
        || state.close_after)
}

fn request_install(
    ui: &AppWindow,
    version: &str,
    paused: bool,
    can_close: impl FnOnce() -> bool,
    launch: impl FnOnce(&str) -> std::io::Result<()>,
) {
    if !about_visible(ui)
        || version.is_empty()
        || paused
        || ui.get_update_handoff()
        || ui.get_update_check_pending()
    {
        return;
    }
    if !can_close() {
        ui.set_update_error("任务或确认操作仍在进行。请完成后再次点击「立即安装」。".into());
        return;
    }
    ui.set_update_error("".into());
    ui.set_update_handoff(true);
    if let Err(error) = launch(version) {
        install_error(ui, format!("无法准备安装：{error}"));
    }
}

fn install_error(ui: &AppWindow, error: String) {
    ui.set_update_handoff(false);
    ui.set_update_error(error.into());
}

fn installer_started(
    ui: &AppWindow,
    stopping: bool,
    can_close: impl FnOnce() -> bool,
    quit: impl FnOnce() -> Result<(), String>,
) {
    if stopping {
        // 整应用协调负责退出；安装回调不能跳过仍在收尾的窗口任务。
        ui.set_update_handoff(false);
        return;
    }
    if let Err(error) = finish_install(can_close(), quit) {
        install_error(ui, error);
    }
}

fn finish_install(
    can_close: bool,
    quit: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // 不使用会弹出「取消任务后退出」的确认路径；安装意图不是取消任务的授权。
    if !can_close {
        return Err(
            "安装器已打开，但仍有任务或确认操作，工具箱未关闭。请关闭安装器后重试。".into(),
        );
    }
    quit().map_err(|error| format!("安装器已打开，但工具箱无法关闭：{error}。请关闭安装器后重试。"))
}

trait UpdateRuntime: Clone + Send + 'static {
    type Accepted: Send + 'static;
    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()>;
    fn post(
        &self,
        ui: &slint::Weak<AppWindow>,
        apply: impl FnOnce(AppWindow) + Send + 'static,
    ) -> bool;
    fn wait(&self, stopped: &mpsc::Receiver<()>, interval: Duration) -> bool;
    fn status(&self) -> Status;
    fn check(&self) -> Result<Status, String>;
    fn install(&self, version: &str) -> Result<Self::Accepted, String>;
    fn complete(&self, accepted: Self::Accepted, leave: bool) -> Result<(), String>;
    fn await_window(&self, decision: impl FnOnce() + Send + 'static) { decision(); }
    fn paused(&self) -> bool;
    fn stopping(&self) -> bool;
    fn quit(&self, state: &RefCell<State>) -> Result<(), String>;
}

#[derive(Clone, Copy)]
struct NativeRuntime;

impl UpdateRuntime for NativeRuntime {
    type Accepted = NativeAccepted;
    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        std::thread::Builder::new().name(name.into()).spawn(work).map(drop)
    }

    fn post(
        &self,
        ui: &slint::Weak<AppWindow>,
        apply: impl FnOnce(AppWindow) + Send + 'static,
    ) -> bool {
        ui.upgrade_in_event_loop(apply).is_ok()
    }

    fn wait(&self, stopped: &mpsc::Receiver<()>, interval: Duration) -> bool {
        wait_for_watch(stopped, interval)
    }

    fn status(&self) -> Status {
        app_update::status()
    }

    fn check(&self) -> Result<Status, String> {
        manual_check()
    }

    fn install(&self, version: &str) -> Result<Self::Accepted, String> {
        start_installer(version)
    }

    fn complete(&self, accepted: Self::Accepted, leave: bool) -> Result<(), String> {
        #[cfg(windows)]
        if leave {
            accepted.leave();
        } else {
            return accepted.decline();
        }
        #[cfg(not(windows))]
        let _ = (accepted, leave);
        Ok(())
    }

    fn paused(&self) -> bool {
        super::exit_paused()
    }

    fn stopping(&self) -> bool {
        super::exit_stopping()
    }

    fn quit(&self, state: &RefCell<State>) -> Result<(), String> {
        super::wiring::quit_window(state).map_err(|error| error.to_string())
    }
}

#[derive(Clone)]
struct WindowUpdate<R> {
    state: Rc<RefCell<State>>,
    clipboard: Weak<super::cross_clipboard::Controller>,
    runtime: R,
}

impl<R: UpdateRuntime> WindowUpdate<R> {
    fn watch(&self, ui: &AppWindow, life: &Arc<()>) -> std::io::Result<mpsc::Sender<()>> {
        let ui = ui.as_weak();
        let life = Arc::downgrade(life);
        let (stop, stopped) = mpsc::channel();
        let runtime = self.runtime.clone();
        self.runtime.spawn("app-update-status", move || {
            poll_while_visible(
                &stopped,
                || runtime.status(),
                |status| {
                    let life = life.clone();
                    runtime.post(&ui, move |ui| present_watch_result(&ui, &life, status))
                },
                |interval| runtime.wait(&stopped, interval),
            );
        })?;
        Ok(stop)
    }

    fn check(&self, ui: &AppWindow) -> std::io::Result<()> {
        let ui = ui.as_weak();
        let runtime = self.runtime.clone();
        self.runtime.spawn("app-update-check", move || {
            let result = runtime.check();
            runtime.post(&ui, move |ui| check_finished(&ui, result));
        })
    }

    fn install(&self, ui: &AppWindow, version: &str) -> std::io::Result<()> {
        let version = version.to_owned();
        let ui = ui.as_weak();
        let runtime = self.runtime.clone();
        self.runtime.spawn("app-update-install", move || {
            let accepted = match runtime.install(&version) {
                Ok(accepted) => accepted,
                Err(error) => {
                    runtime.post(&ui, move |ui| install_error(&ui, error));
                    return;
                }
            };
            let (reply, decision) = mpsc::sync_channel(1);
            runtime.post(&ui, move |ui| {
                ui.invoke_update_installer_started();
                let _ = reply.send(ui.get_update_handoff());
            });
            let worker = runtime.clone();
            runtime.await_window(move || {
                let leave = decision.recv_timeout(Duration::from_secs(3)) == Ok(true);
                if let Err(reason) = worker.complete(accepted, leave) {
                    tracing::warn!(event = "update_parent_decision_failed", reason = %jchtools_foundation::logging::safe_error(&reason));
                    worker.post(&ui, move |ui| install_error(&ui, format!("{} 无法通知安装器取消，请关闭安装器：{reason}", ui.get_update_error())));
                }
            });
        })
    }

    fn can_close(&self, ui: &AppWindow) -> bool {
        let clipboard_sending = self
            .clipboard
            .upgrade()
            .is_some_and(|clipboard| clipboard.sending());
        let state = self.state.borrow();
        #[cfg(windows)]
        return super::app_exit::can_update(ui, &state, clipboard_sending);
        #[cfg(not(windows))]
        can_close(ui, &state, clipboard_sending)
    }
}

fn bind_update(ui: &AppWindow, environment: WindowUpdate<impl UpdateRuntime>, activation: Option<&str>) {
    {
        let weak = ui.as_weak();
        let environment = environment.clone();
        let watch_life = RefCell::new(None);
        ui.on_update_visible_changed(move |visible| {
            let Some(ui) = weak.upgrade() else { return };
            set_watch_visibility(&ui, &mut watch_life.borrow_mut(), visible, |life| {
                environment.watch(&ui, life)
            });
        });
    }
    {
        let weak = ui.as_weak();
        let environment = environment.clone();
        ui.on_update_check(move || {
            let Some(ui) = weak.upgrade() else { return };
            request_check(&ui, environment.runtime.paused(), || environment.check(&ui));
        });
    }
    {
        let weak = ui.as_weak();
        let environment = environment.clone();
        ui.on_update_install(move |version| {
            let Some(ui) = weak.upgrade() else { return };
            request_install(
                &ui,
                version.as_str(),
                environment.runtime.paused(),
                || environment.can_close(&ui),
                |version| environment.install(&ui, version),
            );
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_update_installer_started(move || {
            if let Some(ui) = weak.upgrade() {
                installer_started(
                    &ui,
                    environment.runtime.stopping(),
                    || environment.can_close(&ui),
                    || environment.runtime.quit(&environment.state),
                );
            }
        });
    }
    ui.set_update_enabled(true);
    if let Some(version) = activation.filter(|v| !v.is_empty()) {
        ui.invoke_update_install(version.into());
    }
    ui.invoke_update_visible_changed(about_visible(ui));
}

pub(super) fn wire(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    clipboard: Weak<super::cross_clipboard::Controller>,
) {
    bind_update(
        ui,
        WindowUpdate {
            state: Rc::clone(state),
            clipboard,
            runtime: NativeRuntime,
        },
        app_update::activation(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::model_fixture::model;
    use std::{
        collections::VecDeque,
        sync::{Mutex, MutexGuard},
    };

    type Job = Box<dyn FnOnce() + Send>;

    #[derive(Default)]
    struct Queue {
        work: VecDeque<Job>,
        delivery: VecDeque<Job>,
    }

    #[derive(Default)]
    struct Inputs {
        spawn_error: Option<&'static str>,
        statuses: VecDeque<Status>,
        check: Option<Result<Status, String>>,
        installed_version: Option<String>,
        completed_update: Option<bool>,
        install_failure: Option<String>,
        quit_failure: Option<String>,
        paused: bool,
        stopping: bool,
        quit_requests: u32,
    }

    #[derive(Clone)]
    struct LocalRuntime {
        queue: std::sync::Weak<Mutex<Queue>>,
        inputs: Arc<Mutex<Inputs>>,
    }

    impl UpdateRuntime for LocalRuntime {
        type Accepted = ();
        fn spawn(&self, _: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
            if let Some(error) = self.inputs.lock().unwrap().spawn_error.take() {
                return Err(std::io::Error::other(error));
            }
            self.queue.upgrade().unwrap().lock().unwrap().work.push_back(Box::new(work));
            Ok(())
        }

        fn post(
            &self,
            ui: &slint::Weak<AppWindow>,
            apply: impl FnOnce(AppWindow) + Send + 'static,
        ) -> bool {
            let ui = ui.clone();
            let apply = move || {
                if let Some(ui) = ui.upgrade() {
                    apply(ui);
                }
            };
            self.queue.upgrade().unwrap().lock().unwrap().delivery.push_back(Box::new(apply));
            true
        }

        fn wait(&self, stopped: &mpsc::Receiver<()>, _: Duration) -> bool {
            stopped.try_recv() == Err(mpsc::TryRecvError::Empty)
                && !self.inputs.lock().unwrap().statuses.is_empty()
        }

        fn status(&self) -> Status {
            self.inputs.lock().unwrap().statuses.pop_front().unwrap_or_default()
        }

        fn check(&self) -> Result<Status, String> {
            self.inputs.lock().unwrap().check.take().expect("不应额外发起检查")
        }

        fn install(&self, version: &str) -> Result<Self::Accepted, String> {
            let mut inputs = self.inputs.lock().unwrap();
            inputs.installed_version = Some(version.to_owned());
            inputs.install_failure.take().map_or(Ok(()), Err)
        }

        fn complete(&self, (): Self::Accepted, leave: bool) -> Result<(), String> {
            self.inputs.lock().unwrap().completed_update = Some(leave);
            Ok(())
        }

        fn await_window(&self, decision: impl FnOnce() + Send + 'static) {
            self.queue.upgrade().unwrap().lock().unwrap().delivery.push_back(Box::new(decision));
        }

        fn paused(&self) -> bool {
            self.inputs.lock().unwrap().paused
        }

        fn stopping(&self) -> bool {
            self.inputs.lock().unwrap().stopping
        }

        fn quit(&self, _: &RefCell<State>) -> Result<(), String> {
            let mut inputs = self.inputs.lock().unwrap();
            inputs.quit_requests += 1;
            inputs.quit_failure.take().map_or(Ok(()), Err)
        }
    }

    struct Fixture {
        queue: Arc<Mutex<Queue>>,
        update: WindowUpdate<LocalRuntime>,
    }

    impl Fixture {
        fn new() -> Self {
            let queue = Arc::new(Mutex::new(Queue::default()));
            let update = WindowUpdate {
                state: Rc::new(RefCell::new(super::super::run::initial_state())),
                clipboard: Weak::new(),
                runtime: LocalRuntime {
                    queue: Arc::downgrade(&queue),
                    inputs: Arc::new(Mutex::new(Inputs::default())),
                },
            };
            Self { queue, update }
        }

        fn inputs(&self) -> MutexGuard<'_, Inputs> {
            self.update.runtime.inputs.lock().unwrap()
        }

        fn bind(&self, page: &AppWindow, activation: Option<&str>) {
            bind_update(page, self.update.clone(), activation);
        }

        fn run_workers(&self) {
            loop {
                let work = self.queue.lock().unwrap().work.pop_front();
                let Some(work) = work else { break };
                work();
            }
        }

        fn deliver_next(&self) -> bool {
            let delivery = self.queue.lock().unwrap().delivery.pop_front();
            let Some(delivery) = delivery else { return false };
            delivery();
            true
        }

        fn settle(&self) {
            self.run_workers();
            while self.deliver_next() {}
        }
    }

    fn about() -> AppWindow {
        let page = model();
        page.set_active_page(PageKey::About);
        page
    }

    #[test]
    fn checking_releases_the_ui_after_submission_and_background_failures() {
        let page = model();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        page.invoke_update_check();
        page.set_active_page(PageKey::About);
        fixture.inputs().paused = true;
        page.invoke_update_check();
        fixture.inputs().paused = false;
        page.set_confirm_kind(1);
        page.invoke_update_check();
        page.set_confirm_kind(0);
        present(&page, Status::Downloading(3, 4));
        page.invoke_update_check();
        present(&page, Status::Current);
        page.set_update_handoff(true);
        page.invoke_update_check();
        page.set_update_handoff(false);
        fixture.settle();
        assert!(!page.get_update_check_pending());

        fixture.inputs().spawn_error = Some("资源不足");
        page.invoke_update_check();
        assert!(page.get_update_error().as_str().contains("无法开始检查：资源不足"));
        assert!(!page.get_update_check_pending());
        fixture.inputs().check = Some(Err("后台暂不可用".into()));
        page.invoke_update_check();
        assert!(page.get_update_check_pending() && page.get_update_error().is_empty());
        page.invoke_update_check();
        fixture.run_workers();
        assert!(page.get_update_check_pending());
        fixture.deliver_next();
        assert!(!page.get_update_check_pending());
        assert!(page.get_update_error().as_str().contains("无法检查更新：后台暂不可用"));

        fixture.inputs().check = Some(Ok(Status::Ready("2.1".into())));
        page.invoke_update_check();
        fixture.settle();
        assert!(!page.get_update_check_pending() && page.get_update_error().is_empty());
        assert_eq!(page.get_update_view().version.as_str(), "2.1");
    }

    #[test]
    fn reopening_about_ignores_old_observer_results_and_replaces_manual_check_state() {
        let page = about();
        let fixture = Fixture::new();
        fixture.inputs().spawn_error = Some("线程不可用");
        fixture.bind(&page, None);
        let failed = page.get_update_view();
        assert!(failed.failed && failed.message.as_str().contains("无法读取更新状态"));

        page.invoke_update_visible_changed(true);
        page.set_active_page(PageKey::Organizer);
        page.invoke_update_visible_changed(false);
        page.set_active_page(PageKey::About);

        fixture.inputs().statuses.extend([
            Status::Current,
            Status::Current,
            Status::Ready("旧版本".into()),
        ]);
        page.invoke_update_visible_changed(true);
        page.invoke_update_visible_changed(true);
        fixture.run_workers();
        fixture.deliver_next();
        assert!(page.get_update_view().message.as_str().contains("最新正式版"));
        check_finished(&page, Ok(Status::Checking));
        fixture.deliver_next();
        assert!(!page.get_update_view().working, "与上一轮相同的状态仍应覆盖检查中");

        page.set_active_page(PageKey::Organizer);
        page.invoke_update_visible_changed(false);
        page.set_active_page(PageKey::About);
        page.invoke_update_visible_changed(true);
        fixture.inputs().statuses.push_back(Status::Ready("2.1".into()));
        fixture.deliver_next();
        assert!(page.get_update_view().version.is_empty());
        fixture.settle();
        assert_eq!(page.get_update_view().version.as_str(), "2.1");
        assert!(!page.get_update_view().failed);
    }

    #[test]
    fn hidden_page_does_not_read_update_state_when_its_worker_starts_late() {
        let (stop, stopped) = mpsc::channel();
        drop(stop);
        poll_while_visible(
            &stopped,
            || panic!("离开关于页后无需读取更新状态"),
            |_| panic!("已结束的观察者不能发布状态"),
            |interval| wait_for_watch(&stopped, interval),
        );
    }

    #[test]
    fn hiding_about_during_publication_stops_before_the_next_read() {
        let (stop, stopped) = mpsc::channel();
        let mut stop = Some(stop);
        let mut versions = ["2.1"].into_iter();
        let mut shown = None;
        poll_while_visible(
            &stopped,
            || Status::Ready(versions.next().expect("离开页面后不再读取").into()),
            |status| {
                shown = Some(status);
                drop(stop.take());
                true
            },
            |interval| wait_for_watch(&stopped, interval),
        );
        assert_eq!(shown, Some(Status::Ready("2.1".into())));
    }

    #[test]
    fn installer_revalidates_all_work_and_does_not_short_circuit_coordinated_exit() {
        let page = about();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        fixture.settle();

        let assert_blocked = || {
            page.set_update_error("".into());
            page.invoke_update_install("2".into());
            fixture.settle();
            assert!(
                !page.get_update_handoff() && page.get_update_error().as_str().contains("仍在进行")
            );
            assert!(fixture.inputs().installed_version.is_none());
        };
        for set_blocker in [
            AppWindow::set_busy as fn(&AppWindow, bool),
            |ui, busy| ui.global::<CodeAgentSharing<'_>>().set_trial_active(busy),
            |ui, busy| ui.global::<Meeting<'_>>().set_pending(busy),
            |ui, busy| ui.global::<Meeting<'_>>().set_saving(busy),
            |ui, busy| ui.global::<ClipBridge<'_>>().set_preparing(busy),
            |ui, busy| ui.global::<ClipBridge<'_>>().set_can_test(!busy),
            |ui, busy| ui.set_confirm_kind(if busy { 1 } else { 0 }),
        ] {
            set_blocker(&page, true);
            assert_blocked();
            set_blocker(&page, false);
        }
        fixture.update.state.borrow_mut().close_after = true;
        assert_blocked();
        fixture.update.state.borrow_mut().close_after = false;
        let state = fixture.update.state.borrow();
        #[cfg(windows)]
        assert!(!super::super::app_exit::can_update(&page, &state, true), "发送剪贴板文件时不能退出");
        #[cfg(not(windows))]
        assert!(!can_close(&page, &state, true), "发送剪贴板文件时不能退出");
        drop(state);

        fixture.inputs().spawn_error = Some("开启失败");
        page.invoke_update_install("2".into());
        assert!(
            !page.get_update_handoff() && page.get_update_error().as_str().contains("无法准备安装")
        );

        fixture.inputs().install_failure = Some("后台拒绝接管".into());
        page.invoke_update_install("2".into());
        fixture.settle();
        assert!(!page.get_update_handoff());
        assert!(page.get_update_error().as_str().contains("后台拒绝接管"));
        assert_eq!(fixture.inputs().quit_requests, 0);

        page.invoke_update_install("2".into());
        assert!(page.get_update_handoff() && page.get_update_error().is_empty());
        fixture.run_workers();
        page.global::<Meeting<'_>>().set_pending(true);
        fixture.deliver_next();
        fixture.settle();
        assert!(
            !page.get_update_handoff() && page.get_update_error().as_str().contains("工具箱未关闭")
        );
        assert_eq!(fixture.inputs().quit_requests, 0);

        page.global::<Meeting<'_>>().set_pending(false);
        page.invoke_update_install("2".into());
        fixture.inputs().stopping = true;
        fixture.settle();
        assert!(!page.get_update_handoff() && page.get_update_error().is_empty());
        assert_eq!(fixture.inputs().quit_requests, 0);
    }

    #[cfg(windows)]
    #[test]
    fn installer_waits_for_frontend_operations_after_switching_to_about() {
        let page = about();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        fixture.settle();

        let operations: [fn(&AppWindow, bool); 3] = [
            |ui, busy| ui.global::<CodeAgentSharing<'_>>().set_center_test_busy(busy),
            AppWindow::set_scheduled_pending,
            |ui, busy| ui.set_welink_operation(if busy { "正在启动".into() } else { "".into() }),
        ];
        for set_busy in operations {
            set_busy(&page, true);
            page.invoke_update_install("2.1".into());
            fixture.settle();
            assert!(page.get_update_error().as_str().contains("仍在进行"));
            assert!(!page.get_update_handoff());
            assert!(fixture.inputs().installed_version.is_none());
            assert_eq!(fixture.inputs().quit_requests, 0);
            set_busy(&page, false);
        }

        page.invoke_update_install("2.1".into());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_version.as_deref(), Some("2.1"));
        assert_eq!(fixture.inputs().quit_requests, 1);
    }

    #[test]
    fn accepted_update_reports_a_late_window_blocker_without_retrying_install() {
        let page = about();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        fixture.settle();
        page.invoke_update_install("2.1".into());
        fixture.run_workers();
        fixture.inputs().paused = true;
        page.global::<Meeting<'_>>().set_pending(true);
        fixture.settle();
        assert!(page.get_update_error().as_str().contains("仍有任务"));
        assert_eq!(fixture.inputs().quit_requests, 0);
        assert_eq!(fixture.inputs().completed_update, Some(false));
        page.invoke_update_install("2.2".into());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_version.as_deref(), Some("2.1"));
    }

    #[test]
    fn notification_only_begins_installation_for_an_authorized_version_on_the_about_page() {
        for (screen, activation) in [(PageKey::About, None), (PageKey::About, Some("")), (PageKey::Organizer, Some("2.1"))] {
            let page = model();
            page.set_active_page(screen);
            let fixture = Fixture::new();
            fixture.bind(&page, activation);
            fixture.settle();
            assert!(fixture.inputs().installed_version.is_none());
            assert!(!page.get_update_handoff());
        }

        let page = about();
        let fixture = Fixture::new();
        fixture.bind(&page, Some("2.1"));
        assert!(page.get_update_handoff());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_version.as_deref(), Some("2.1"));
        assert_eq!(fixture.inputs().quit_requests, 1);
    }

    #[test]
    fn status_view_clears_old_controls_and_uses_bounded_progress() {
        for (received, total, percent) in [
            (1, 3, 33_u8),
            (20, 10, 100),
            (9, 0, 0),
            (u64::MAX, u64::MAX, 100),
        ] {
            let view = update_view(Status::Downloading(received, total));
            assert!(view.working && !view.failed && view.version.is_empty());
            assert_eq!(view.progress, f32::from(percent) / 100.0);
            assert!(view.message.as_str().ends_with(&format!("{percent}%")));
        }
        let view = update_view(Status::Ready("1.2.3".into()));
        assert_eq!(view.version.as_str(), "1.2.3");
        assert!(view.message.as_str().contains("已下载并验证"));
        assert!(!view.working);
        let view = update_view(Status::Failed("磁盘写入失败".into()));
        assert!(view.failed && view.version.is_empty());
        assert_eq!(view.message.as_str(), "更新未完成：磁盘写入失败");
        assert_eq!(view.progress, -1.0);
        assert!(update_view(Status::Checking).working);
        assert!(update_view(Status::Installing).working);
        assert!(update_view(Status::Current)
            .message
            .as_str()
            .contains("最新正式版"));
        assert!(!update_view(Status::Idle).working);
    }

    #[test]
    fn poll_accelerates_work_and_stops_when_page_no_longer_accepts_updates() {
        let mut statuses = [
            Status::Checking,
            Status::Downloading(1, 2),
            Status::Ready("2".into()),
            Status::Idle,
        ]
        .into_iter();
        let mut waits = Vec::new();
        poll_updates(
            || Some(statuses.next().expect("不再发布后不能继续轮询")),
            |state| !matches!(state, Status::Idle),
            |interval| {
                waits.push(interval);
                true
            },
        );
        assert_eq!(
            waits,
            [
                Duration::from_millis(400),
                Duration::from_millis(400),
                Duration::from_secs(2)
            ]
        );

        let mut statuses = [Status::Current].into_iter();
        poll_updates(
            || Some(statuses.next().expect("停止后不能再次读取状态")),
            |state| matches!(state, Status::Current),
            |_| false,
        );
    }

    #[test]
    fn unauthorized_install_leaves_an_existing_error_and_handoff_untouched() {
        for (about, version, paused, handing_off, checking) in [
            (false, "1", false, false, false),
            (true, "", false, false, false),
            (true, "1", true, false, false),
            (true, "1", false, true, false),
            (true, "1", false, false, true),
        ] {
            let page = model();
            page.set_active_page(if about { PageKey::About } else { PageKey::Organizer });
            page.set_update_handoff(handing_off);
            page.set_update_check_pending(checking);
            page.set_update_error("先前的失败详情".into());

            request_install(
                &page,
                version,
                paused,
                || panic!("不应为无效请求检查退出条件"),
                |_| panic!("无效请求不能启动安装器"),
            );

            assert_eq!(page.get_update_error().as_str(), "先前的失败详情");
            assert_eq!(page.get_update_handoff(), handing_off);
        }
    }

    #[test]
    fn installer_completion_does_not_cancel_late_tasks_and_reports_quit_failure() {
        let busy = finish_install(false, || panic!("安装意图不能取消后来开始的任务")).unwrap_err();
        assert!(busy.contains("仍有任务或确认操作") && busy.contains("请关闭安装器后重试"));
        let failure = finish_install(true, || Err("事件循环已失效".into())).unwrap_err();
        assert!(failure.contains("事件循环已失效") && failure.contains("请关闭安装器后重试"));
        assert_eq!(finish_install(true, || Ok(())), Ok(()));
    }

}
