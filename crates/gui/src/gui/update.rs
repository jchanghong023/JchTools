use super::{AppWindow, ComponentHandle, PageKey, RefCell};
use jchtools_assets::app_update::{self, Observation, Status};
use jchtools_ui::UpdateView;
use std::{
    sync::{atomic::{AtomicU64, Ordering}, mpsc, Arc},
    time::Duration,
};

fn update_view(observation: impl Into<Observation>) -> UpdateView {
    let Observation { status, installable } = observation.into();
    let mut view = UpdateView {
        progress: -1.0,
        version: installable.unwrap_or_default().into(),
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
        Status::Ready(version) => format!("版本 {version} 已下载并验证。").into(),
        Status::Failed(error) => {
            view.failed = true;
            format!("更新未完成：{error}").into()
        }
        Status::Current => "当前已是最新正式版。".into(),
        Status::Installing => {
            view.working = true;
            "正在处理安装请求。你可以继续使用工具箱。".into()
        }
    };
    view
}

fn about_visible(ui: &AppWindow) -> bool {
    ui.get_active_page() == PageKey::About
}

fn present(ui: &AppWindow, status: impl Into<Observation>) {
    let view = update_view(status);
    // 手动检查和轮询都会更新页面。两次轮询之间可能已显示过「检查中」，
    // 因此只能对照页面当前内容去重，不能跳过和上次轮询相同的结果。
    if ui.get_update_view() != view {
        ui.set_update_view(view);
    }
}

fn poll_updates(
    mut read: impl FnMut() -> Option<Observation>,
    mut publish: impl FnMut(Observation) -> bool,
    mut wait: impl FnMut(Duration) -> bool,
) {
    while let Some(status) = read() {
        let interval = if matches!(status.status, Status::Checking | Status::Downloading(..)) {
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
    mut read: impl FnMut() -> Observation,
    publish: impl FnMut(Observation) -> bool,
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

fn present_watch_result(
    ui: &AppWindow,
    life: &std::sync::Weak<()>,
    status: Observation,
    fresh: bool,
) {
    if fresh && life.strong_count() != 0 && about_visible(ui) && !ui.get_update_check_pending() {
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
        || ui.get_update_install_pending()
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

fn check_finished(ui: &AppWindow, result: Result<Observation, String>) {
    ui.set_update_check_pending(false);
    match result {
        Ok(status) => present(ui, status),
        Err(error) => ui.set_update_error(format!("无法检查更新：{error}").into()),
    }
}

fn manual_check() -> Result<Observation, String> {
    #[cfg(windows)]
    if let Some(operation_id) = super::snap_ocr::snap_check_updates()? {
        tracing::info!(event = "manual_update_check_accepted", operation_id,
            "后台已公布本轮或复用中的检查状态");
        // 后台应答前已持锁公布本轮进度；此处观察的只能是该轮或更新的状态。
        return Ok(app_update::status());
    }
    Ok(app_update::check())
}

pub(super) fn start_snap_background<T>(start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    #[cfg(windows)]
    if jchtools_foundation::app_exit::exiting()? {
        return Err("正在退出或维护，暂不启动后台".into());
    }
    start()
}

fn request_install(
    ui: &AppWindow,
    version: &str,
    launch: impl FnOnce(&str) -> std::io::Result<()>,
) {
    // 同一回调也处理经过一次性票据验证的通知，不依赖关于页是否成功显示。
    if version.is_empty() || ui.get_update_install_pending() {
        return;
    }
    ui.set_update_error("".into());
    ui.set_update_install_pending(true);
    if let Err(error) = launch(version) {
        ui.set_update_install_pending(false);
        tracing::warn!(event = "update_installer_submission_failed", %error);
    }
}

trait UpdateRuntime: Clone + Send + 'static {
    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()>;
    fn post(
        &self,
        ui: &slint::Weak<AppWindow>,
        apply: impl FnOnce(AppWindow) + Send + 'static,
    ) -> bool;
    fn wait(&self, stopped: &mpsc::Receiver<()>, interval: Duration) -> bool;
    fn status(&self) -> Observation;
    fn check(&self) -> Result<Observation, String>;
    fn install(&self, version: &str) -> Result<(), String>;
    fn paused(&self) -> bool;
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

    fn status(&self) -> Observation {
        app_update::status()
    }

    fn check(&self) -> Result<Observation, String> {
        manual_check()
    }

    fn install(&self, version: &str) -> Result<(), String> {
        app_update::install(version)
    }

    fn paused(&self) -> bool {
        super::exit_paused()
    }
}

#[derive(Clone)]
struct WindowUpdate<R> {
    runtime: R,
    check_epoch: Arc<AtomicU64>,
}

impl<R> WindowUpdate<R> {
    fn new(runtime: R) -> Self {
        Self { runtime, check_epoch: Arc::new(AtomicU64::new(0)) }
    }
}

impl<R: UpdateRuntime> WindowUpdate<R> {
    fn watch(&self, ui: &AppWindow, life: &Arc<()>) -> std::io::Result<mpsc::Sender<()>> {
        let ui = ui.as_weak();
        let life = Arc::downgrade(life);
        let (stop, stopped) = mpsc::channel();
        let runtime = self.runtime.clone();
        let epoch = Arc::clone(&self.check_epoch);
        self.runtime.spawn("app-update-status", move || {
            let read_epoch = std::cell::Cell::new(0);
            poll_while_visible(
                &stopped,
                || {
                    read_epoch.set(epoch.load(Ordering::Acquire));
                    runtime.status()
                },
                |status| {
                    let life = life.clone();
                    let captured = read_epoch.get();
                    let epoch = Arc::clone(&epoch);
                    runtime.post(&ui, move |ui| {
                        present_watch_result(&ui, &life, status, epoch.load(Ordering::Acquire) == captured);
                    })
                },
                |interval| runtime.wait(&stopped, interval),
            );
        })?;
        Ok(stop)
    }

    fn check(&self, ui: &AppWindow) -> std::io::Result<()> {
        let ui = ui.as_weak();
        let runtime = self.runtime.clone();
        self.check_epoch.fetch_add(1, Ordering::AcqRel);
        let epoch = Arc::clone(&self.check_epoch);
        self.runtime.spawn("app-update-check", move || {
            let result = runtime.check();
            runtime.post(&ui, move |ui| {
                // 排除接单后、但是用户这次反馈送达前已读取的轮询快照。
                epoch.fetch_add(1, Ordering::AcqRel);
                check_finished(&ui, result);
            });
        })
    }

    fn install(&self, ui: &AppWindow, version: &str) -> std::io::Result<()> {
        let version = version.to_owned();
        let ui = ui.as_weak();
        let runtime = self.runtime.clone();
        self.runtime.spawn("app-update-install", move || {
            // 安装详情只记日志；关于页从共享状态读取实际进程是否仍在运行。
            let _ = runtime.install(&version);
            runtime.post(&ui, |ui| ui.set_update_install_pending(false));
        })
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
        ui.on_update_install(move |version| {
            let Some(ui) = weak.upgrade() else { return };
            if !environment.runtime.paused() {
                request_install(&ui, version.as_str(), |version| environment.install(&ui, version));
            }
        });
    }
    ui.set_update_enabled(true);
    if let Some(version) = activation.filter(|v| !v.is_empty()) {
        ui.invoke_update_install(version.into());
    }
    ui.invoke_update_visible_changed(about_visible(ui));
}

pub(super) fn wire(ui: &AppWindow) {
    let website = env!("CARGO_PKG_REPOSITORY");
    ui.set_about_website(website.into());
    ui.on_about_open_website(move || {
        tracing::info!(event = "project_website_open_requested", website);
        if let Err(error) = open::that(website) {
            tracing::warn!(event = "project_website_open_failed", %error);
        } else {
            tracing::info!(event = "project_website_open_dispatched", website);
        }
    });
    bind_update(ui, WindowUpdate::new(NativeRuntime), app_update::activation());
}

#[cfg(windows)]
pub(super) fn install_notification(ui: &AppWindow, version: &str) {
    if !NativeRuntime.paused() {
        let update = WindowUpdate::new(NativeRuntime);
        request_install(ui, version, |version| update.install(ui, version));
    }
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
        installed_versions: Vec<String>,
        install_failure: Option<String>,
        paused: bool,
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

        fn status(&self) -> Observation {
            self.inputs.lock().unwrap().statuses.pop_front().unwrap_or_default().into()
        }

        fn check(&self) -> Result<Observation, String> {
            self.inputs.lock().unwrap().check.take().expect("不应额外发起检查").map(Into::into)
        }

        fn install(&self, version: &str) -> Result<(), String> {
            let mut inputs = self.inputs.lock().unwrap();
            inputs.installed_versions.push(version.to_owned());
            inputs.install_failure.take().map_or(Ok(()), Err)
        }

        fn paused(&self) -> bool {
            self.inputs.lock().unwrap().paused
        }
    }

    struct Fixture {
        queue: Arc<Mutex<Queue>>,
        update: WindowUpdate<LocalRuntime>,
    }

    impl Fixture {
        fn new() -> Self {
            let queue = Arc::new(Mutex::new(Queue::default()));
            let update = WindowUpdate::new(LocalRuntime {
                queue: Arc::downgrade(&queue),
                inputs: Arc::new(Mutex::new(Inputs::default())),
            });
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
        page.set_update_install_pending(true);
        page.invoke_update_check();
        page.set_update_install_pending(false);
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
    fn queued_old_poll_does_not_replace_acknowledged_check_progress() {
        let page = about();
        let fixture = Fixture::new();
        fixture.inputs().statuses.push_back(Status::Current);
        fixture.bind(&page, None);
        fixture.run_workers(); // the old result has been read but not delivered
        fixture.inputs().check = Some(Ok(Status::Checking));
        page.invoke_update_check();
        fixture.run_workers();
        assert!(fixture.deliver_next());
        assert!(page.get_update_check_pending());
        assert!(!page.get_update_view().message.as_str().contains("当前已是最新"));
        assert!(fixture.deliver_next());
        assert!(!page.get_update_check_pending());
        assert!(page.get_update_view().working);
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
        check_finished(&page, Ok(Status::Checking.into()));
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
            || Status::Ready(versions.next().expect("离开页面后不再读取").into()).into(),
            |status| {
                shown = Some(status);
                drop(stop.take());
                true
            },
            |interval| wait_for_watch(&stopped, interval),
        );
        assert_eq!(shown, Some(Status::Ready("2.1".into()).into()));
    }

    #[test]
    fn busy_tools_are_left_running_when_the_wizard_opens() {
        use jchtools_ui::Meeting;

        let page = about();
        let fixture = Fixture::new();
        fixture.bind(&page, None);
        fixture.settle();
        page.set_busy(true);
        page.global::<Meeting<'_>>().set_pending(true);

        page.invoke_update_install("2.1".into());
        page.invoke_update_install("2.1".into());
        assert!(page.get_update_install_pending());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_versions.as_slice(), ["2.1"]);
        assert!(page.get_busy() && page.global::<Meeting<'_>>().get_pending());
        assert!(!page.get_update_install_pending());
        assert!(!page.get_update_view().failed);
        assert!(page.get_update_error().is_empty());
    }

    #[test]
    fn failed_update_check_preserves_install_entry_for_a_previous_package() {
        let page = about();
        present(&page, Observation {
            status: Status::Failed("本次网络连接失败".into()),
            installable: Some("2.1.0".into()),
        });
        let view = page.get_update_view();
        assert!(view.failed && view.message.as_str().contains("本次网络连接失败"));
        assert_eq!(view.version.as_str(), "2.1.0");
    }

    #[test]
    fn failed_install_submissions_leave_the_ready_package_without_feedback_or_replay() {
        let page = about();
        let fixture = Fixture::new();
        fixture.inputs().statuses.push_back(Status::Ready("2.1".into()));
        fixture.bind(&page, None);
        fixture.settle();

        fixture.inputs().spawn_error = Some("工作线程无法启动");
        page.invoke_update_install("2.1".into());
        fixture.settle();
        assert!(fixture.inputs().installed_versions.is_empty());
        assert!(!page.get_update_install_pending());
        assert!(page.get_update_error().is_empty());

        fixture.inputs().install_failure = Some("启动被系统阻止".into());
        page.invoke_update_install("2.1".into());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_versions.as_slice(), ["2.1"]);
        assert_eq!(page.get_update_view().version.as_str(), "2.1");
        assert!(!page.get_update_install_pending());
        assert!(page.get_update_error().is_empty());
    }

    #[test]
    fn authorized_notification_can_launch_without_navigating_away_from_a_tool() {
        let page = model();
        page.set_active_page(PageKey::Organizer);
        page.set_confirm_kind(1);
        let fixture = Fixture::new();
        fixture.bind(&page, Some(""));
        fixture.settle();
        assert!(fixture.inputs().installed_versions.is_empty());

        fixture.bind(&page, Some("2.1"));
        fixture.settle();
        assert_eq!(fixture.inputs().installed_versions.as_slice(), ["2.1"]);
        assert_eq!(page.get_active_page(), PageKey::Organizer);
        assert_eq!(page.get_confirm_kind(), 1);
        assert!(!page.get_update_install_pending());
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
        let installing = update_view(Status::Installing);
        assert!(installing.working);
        assert!(!installing.message.as_str().contains("已打开"));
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
            || Some(statuses.next().expect("不再发布后不能继续轮询").into()),
            |state| !matches!(state.status, Status::Idle),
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
            || Some(statuses.next().expect("停止后不能再次读取状态").into()),
            |state| matches!(state.status, Status::Current),
            |_| false,
        );
    }

}
