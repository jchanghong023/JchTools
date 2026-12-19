use super::{gui_activity_in_flight, AppWindow, ComponentHandle, Rc, RefCell, State};
use jchtools_assets::app_update::{self, Status};
use jchtools_ui::{ClipBridge, CodeAgentSharing, Meeting, UpdateView};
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
            let message = format!("版本 {version} 已下载并验证。打开安装器后，工具箱将正常关闭。");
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
            "安装器正在使用此更新。".into()
        }
    };
    view
}

fn about_visible(ui: &AppWindow) -> bool {
    ui.get_screen() == 1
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
    return check_updates(&WindowsUpdate);
    #[cfg(not(windows))]
    Ok(app_update::check())
}

fn start_installer(version: &str) -> Result<(), String> {
    #[cfg(windows)]
    return take_over(&WindowsUpdate, version);
    #[cfg(not(windows))]
    app_update::install(version, || Ok(()))
}

#[cfg(windows)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum SnapUpdate {
    Check,
    CanShutdown,
    Shutdown,
}

#[cfg(windows)]
trait UpdateBackend {
    type SnapProcess;

    fn snap(&self, request: SnapUpdate) -> Result<Option<Self::SnapProcess>, String>;
    fn xberg(&self, stop: bool) -> Result<(), String>;
    fn wait_for_snap(&self, process: Self::SnapProcess) -> Result<(), String>;
    fn status(&self) -> Status;
    fn check(&self) -> Status;
    fn install(
        &self,
        version: &str,
        prepare: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String>;
}

#[cfg(windows)]
fn check_updates(backend: &impl UpdateBackend) -> Result<Status, String> {
    if backend.snap(SnapUpdate::Check)?.is_some() {
        Ok(backend.status())
    } else {
        Ok(backend.check())
    }
}

#[cfg(windows)]
fn take_over(backend: &impl UpdateBackend, version: &str) -> Result<(), String> {
    backend.install(version, || {
        if backend.snap(SnapUpdate::CanShutdown)?.is_none() {
            backend.xberg(false)?;
        }
        Ok(())
    })?;

    // 安装器启动前只询问授权；启动后才实际停止后台，且只在截图后台不存在时回退。
    let stop = || match backend.snap(SnapUpdate::Shutdown)? {
        Some(process) => backend.wait_for_snap(process),
        None => backend.xberg(true),
    };
    stop().map_err(|error| format!("安装器已打开，但无法安全退出：{error}。请关闭安装器后重试。"))
}

#[cfg(windows)]
struct WindowsUpdate;

#[cfg(windows)]
impl UpdateBackend for WindowsUpdate {
    type SnapProcess = std::os::windows::io::OwnedHandle;

    fn snap(&self, request: SnapUpdate) -> Result<Option<Self::SnapProcess>, String> {
        super::snap_ocr::snap_update_request(match request {
            SnapUpdate::Check => "check-updates",
            SnapUpdate::CanShutdown => "can-shutdown-for-update",
            SnapUpdate::Shutdown => "shutdown-for-update",
        })
    }

    fn xberg(&self, stop: bool) -> Result<(), String> {
        jchtools_xberg::xberg_runtime::background_control_for_update(stop)
    }

    fn wait_for_snap(&self, process: Self::SnapProcess) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: 持有已核实的进程句柄；只等待它正常退出，不终止进程。
        let result = unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 5_000) };
        snap_wait_result(result, std::io::Error::last_os_error)
    }

    fn status(&self) -> Status {
        app_update::status()
    }

    fn check(&self) -> Status {
        app_update::check()
    }

    fn install(
        &self,
        version: &str,
        prepare: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        app_update::install(version, prepare)
    }
}

#[cfg(windows)]
fn snap_wait_result(
    result: u32,
    last_error: impl FnOnce() -> std::io::Error,
) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0};
    match result {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_FAILED => Err(format!("无法等待截图后台退出：{}", last_error())),
        _ => Err("截图后台未在等待时间内退出".into()),
    }
}

fn can_close(ui: &AppWindow, clipboard_sending: bool, closing_after_task: bool) -> bool {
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
        || closing_after_task)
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

fn install_finished(ui: &AppWindow, result: Result<(), String>, started: impl FnOnce()) {
    match result {
        Ok(()) => started(),
        Err(error) => install_error(ui, error),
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
    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()>;
    fn post(
        &self,
        ui: &slint::Weak<AppWindow>,
        apply: impl FnOnce(AppWindow) + Send + 'static,
    ) -> bool;
    fn wait(&self, stopped: &mpsc::Receiver<()>, interval: Duration) -> bool;
    fn status(&self) -> Status;
    fn check(&self) -> Result<Status, String>;
    fn install(&self, version: &str) -> Result<(), String>;
    fn paused(&self) -> bool;
    fn stopping(&self) -> bool;
    fn quit(&self, state: &RefCell<State>) -> Result<(), String>;
}

#[derive(Clone, Copy)]
struct NativeRuntime;

impl UpdateRuntime for NativeRuntime {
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

    fn install(&self, version: &str) -> Result<(), String> {
        start_installer(version)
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
            let result = runtime.install(&version);
            runtime.post(&ui, move |ui| {
                install_finished(&ui, result, || ui.invoke_update_installer_started());
            });
        })
    }

    fn can_close(&self, ui: &AppWindow) -> bool {
        let clipboard_sending = self
            .clipboard
            .upgrade()
            .is_some_and(|clipboard| clipboard.sending());
        let closing_after_task = self.state.borrow().close_after;
        can_close(ui, clipboard_sending, closing_after_task)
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
        cell::Cell,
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
        install_failure: Option<String>,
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

        fn install(&self, version: &str) -> Result<(), String> {
            let mut inputs = self.inputs.lock().unwrap();
            inputs.installed_version = Some(version.to_owned());
            inputs.install_failure.take().map_or(Ok(()), Err)
        }

        fn paused(&self) -> bool {
            self.inputs.lock().unwrap().paused
        }

        fn stopping(&self) -> bool {
            self.inputs.lock().unwrap().stopping
        }

        fn quit(&self, _: &RefCell<State>) -> Result<(), String> {
            self.inputs.lock().unwrap().quit_requests += 1;
            Ok(())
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
        page.set_screen(1);
        page
    }

    #[test]
    fn checking_releases_the_ui_after_submission_and_background_failures() {
        let page = model();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        page.invoke_update_check();
        page.set_screen(1);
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
        page.set_screen(0);
        page.invoke_update_visible_changed(false);
        page.set_screen(1);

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

        page.set_screen(0);
        page.invoke_update_visible_changed(false);
        page.set_screen(1);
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
        assert!(!can_close(&page, true, false), "发送剪贴板文件时不能退出");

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

    #[test]
    fn notification_only_begins_installation_for_an_authorized_version_on_the_about_page() {
        for (screen, activation) in [(1, None), (1, Some("")), (0, Some("2.1"))] {
            let page = model();
            page.set_screen(screen);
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
            page.set_screen(if about { 1 } else { 0 });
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

    #[cfg(windows)]
    mod windows {
        use super::*;
        use std::collections::VecDeque;

        #[derive(Debug)]
        enum Step {
            Snap(SnapUpdate, Result<Option<u32>, &'static str>),
            Xberg(bool, Result<(), &'static str>),
            ReadStatus(Status),
            DirectCheck(Status),
            Launch(Result<(), &'static str>),
            Wait(u32, u32),
        }

        struct Backend(RefCell<VecDeque<Step>>);

        impl Backend {
            fn new(steps: impl IntoIterator<Item = Step>) -> Self {
                Self(RefCell::new(steps.into_iter().collect()))
            }

            fn next(&self) -> Step {
                self.0.borrow_mut().pop_front().expect("意外的额外操作")
            }

            fn assert_finished(&self) {
                assert!(self.0.borrow().is_empty(), "漏掉应执行的操作");
            }
        }

        impl UpdateBackend for Backend {
            type SnapProcess = u32;

            fn snap(&self, request: SnapUpdate) -> Result<Option<u32>, String> {
                match self.next() {
                    Step::Snap(expected, reply) if request == expected => {
                        reply.map_err(str::to_owned)
                    }
                    step => panic!("{request:?} 不应在 {step:?} 时执行"),
                }
            }

            fn xberg(&self, stop: bool) -> Result<(), String> {
                match self.next() {
                    Step::Xberg(expected, reply) if stop == expected => reply.map_err(str::to_owned),
                    step => panic!("不能在 {step:?} 时请求共享后台"),
                }
            }

            fn status(&self) -> Status {
                match self.next() {
                    Step::ReadStatus(status) => status,
                    step => panic!("不能在 {step:?} 时直接读取更新结果"),
                }
            }

            fn check(&self) -> Status {
                match self.next() {
                    Step::DirectCheck(status) => status,
                    step => panic!("不能在 {step:?} 时直接检查更新"),
                }
            }

            fn install(
                &self,
                _: &str,
                prepare: impl FnOnce() -> Result<(), String>,
            ) -> Result<(), String> {
                prepare()?;
                match self.next() {
                    Step::Launch(reply) => reply.map_err(str::to_owned),
                    step => panic!("不能在 {step:?} 时启动安装器"),
                }
            }

            fn wait_for_snap(&self, process: u32) -> Result<(), String> {
                match self.next() {
                    Step::Wait(expected, result) if process == expected => {
                        snap_wait_result(result, || std::io::Error::other("句柄等待失败"))
                    }
                    step => panic!("不能在 {step:?} 时等待进程 {process}"),
                }
            }
        }

        #[test]
        fn manual_check_only_falls_back_when_background_is_missing() {
            use Step::*;
            let page = about();
            let backend = Backend::new([
                Snap(SnapUpdate::Check, Ok(Some(12))),
                ReadStatus(Status::Ready("2.1".into())),
            ]);
            request_check(&page, false, || Ok(()));
            check_finished(&page, check_updates(&backend));
            backend.assert_finished();
            assert_eq!(page.get_update_view().version.as_str(), "2.1");
            assert!(!page.get_update_check_pending() && page.get_update_error().is_empty());

            let backend = Backend::new([
                Snap(SnapUpdate::Check, Ok(None)),
                DirectCheck(Status::Current),
            ]);
            request_check(&page, false, || Ok(()));
            check_finished(&page, check_updates(&backend));
            backend.assert_finished();
            assert!(page.get_update_view().version.is_empty());
            assert!(page.get_update_view().message.as_str().contains("已是最新正式版"));

            let backend = Backend::new([Snap(SnapUpdate::Check, Err("后台拒绝检查"))]);
            request_check(&page, false, || Ok(()));
            check_finished(&page, check_updates(&backend));
            backend.assert_finished();
            assert!(!page.get_update_check_pending());
            assert!(page.get_update_error().as_str().contains("后台拒绝检查"));
        }

        #[test]
        fn install_authorization_cannot_be_bypassed_and_denial_allows_retry() {
            use SnapUpdate::{CanShutdown, Shutdown};
            use Step::{Launch, Snap, Wait, Xberg};

            let page = about();
            present(&page, Status::Ready("2.1".into()));
            for (steps, reason) in [
                (
                    vec![Snap(CanShutdown, Err("截图任务正忙"))],
                    "截图任务正忙",
                ),
                (
                    vec![
                        Snap(CanShutdown, Ok(None)),
                        Xberg(false, Err("共享后台正忙")),
                    ],
                    "共享后台正忙",
                ),
                (
                    vec![
                        Snap(CanShutdown, Ok(None)),
                        Xberg(false, Ok(())),
                        Launch(Err("无法打开安装器")),
                    ],
                    "无法打开安装器",
                ),
            ] {
                let backend = Backend::new(steps);
                let version = page.get_update_view().version;
                request_install(&page, version.as_str(), false, || true, |_| Ok(()));
                assert!(page.get_update_handoff() && page.get_update_error().is_empty());
                install_finished(&page, take_over(&backend, "2.1"), || {
                    panic!("安装器未打开，不能关闭工具箱")
                });
                backend.assert_finished();
                let error = page.get_update_error();
                assert!(!page.get_update_handoff() && error.as_str().contains(reason));
                assert!(!error.as_str().contains("安装器已打开"));
                assert_eq!(page.get_update_view().version.as_str(), "2.1");
            }

            let backend = Backend::new([
                Snap(CanShutdown, Ok(Some(10))),
                Launch(Ok(())),
                Snap(Shutdown, Ok(Some(11))),
                Wait(11, windows_sys::Win32::Foundation::WAIT_OBJECT_0),
            ]);
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            let quit = Cell::new(false);
            install_finished(&page, take_over(&backend, "2.1"), || {
                installer_started(&page, false, || true, || {
                    quit.set(true);
                    Ok(())
                });
            });
            backend.assert_finished();
            assert!(quit.get() && page.get_update_error().is_empty());
        }

        #[test]
        fn failed_background_shutdown_releases_handoff_without_quitting_the_gui() {
            use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_TIMEOUT};
            use SnapUpdate::{CanShutdown, Shutdown};
            use Step::{Launch, Snap, Wait, Xberg};

            let page = about();
            for (shutdown, reason) in [
                (
                    vec![Snap(Shutdown, Err("截图后台拒绝退出"))],
                    "截图后台拒绝退出",
                ),
                (
                    vec![Snap(Shutdown, Ok(Some(22))), Wait(22, WAIT_TIMEOUT)],
                    "未在等待时间内退出",
                ),
                (
                    vec![Snap(Shutdown, Ok(Some(22))), Wait(22, WAIT_FAILED)],
                    "无法等待截图后台退出：句柄等待失败",
                ),
                (
                    vec![Snap(Shutdown, Ok(None)), Xberg(true, Err("共享后台拒绝退出"))],
                    "共享后台拒绝退出",
                ),
            ] {
                let backend = Backend::new(
                    [Snap(CanShutdown, Ok(Some(11))), Launch(Ok(()))]
                        .into_iter()
                        .chain(shutdown),
                );
                request_install(&page, "2.1", false, || true, |_| Ok(()));
                assert!(page.get_update_handoff());
                install_finished(&page, take_over(&backend, "2.1"), || {
                    panic!("后台尚未安全退出，不能关闭工具箱")
                });
                backend.assert_finished();
                assert!(!page.get_update_handoff());
                let error = page.get_update_error();
                assert!(
                    error.as_str().contains(reason) && error.as_str().contains("请关闭安装器后重试")
                );
            }

            let backend = Backend::new([
                Snap(CanShutdown, Ok(None)),
                Xberg(false, Ok(())),
                Launch(Ok(())),
                Snap(Shutdown, Ok(None)),
                Xberg(true, Ok(())),
            ]);
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            install_finished(&page, take_over(&backend, "2.1"), || {
                installer_started(&page, false, || true, || Err("事件循环已失效".into()));
            });
            backend.assert_finished();
            assert!(!page.get_update_handoff());
            assert!(page.get_update_error().as_str().contains("工具箱无法关闭：事件循环已失效"));
        }
    }
}
