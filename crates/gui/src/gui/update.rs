#[cfg(not(windows))]
use super::gui_activity_in_flight;
use super::{AppWindow, ComponentHandle, Rc, RefCell, State};
use jchtools_assets::app_update::{self, Status};
#[cfg(any(test, not(windows)))]
use jchtools_ui::{ClipBridge, CodeAgentSharing, Meeting};
use jchtools_ui::UpdateView;
use std::{
    rc::Weak,
    sync::{mpsc, Arc, Mutex},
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

// 停止前等现有启动流程结束；更新交接期间不允许监督线程再次拉起后台。
static SNAP_START_PAUSED: Mutex<bool> = Mutex::new(false);

pub(super) fn start_snap_background<T>(
    start: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let paused = SNAP_START_PAUSED.lock().map_err(|_| "截图后台启动状态异常")?;
    if *paused {
        return Err("正在交接安装，暂不启动截图后台".into());
    }
    start()
}

#[cfg(windows)]
type NativeRecovery = Option<StoppedBackground<ReconnectPlan>>;
#[cfg(not(windows))]
type NativeRecovery = ();

fn start_installer(version: &str) -> Result<NativeRecovery, String> {
    #[cfg(windows)]
    return take_over(&WindowsUpdate, version, super::app_exit::approve_update);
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
    type Reconnect;

    fn snap(&self, request: SnapUpdate) -> Result<Option<Self::SnapProcess>, String>;
    fn xberg(&self, stop: bool) -> Result<(), String>;
    fn wait_for_snap(&self, process: Self::SnapProcess) -> Result<(), String>;
    fn pause_reconnect(
        &self,
        resident: Option<&Self::SnapProcess>,
    ) -> Result<Self::Reconnect, String>;
    fn recover_background(&self, reconnect: Self::Reconnect, restart_snap: bool) -> Result<(), String>;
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
struct StoppedBackground<R> {
    reconnect: R,
    restart_snap: bool,
}

#[cfg(windows)]
fn take_over<B: UpdateBackend>(
    backend: &B,
    version: &str,
    mut approve_window: impl FnMut() -> Result<(), String>,
) -> Result<Option<StoppedBackground<B::Reconnect>>, String> {
    let mut reconnect = None;
    let mut restart_snap = false;
    let result = backend.install(version, || {
        let resident = backend.snap(SnapUpdate::CanShutdown)?;
        if resident.is_none() {
            backend.xberg(false)?;
        }
        approve_window()?;
        reconnect = Some(backend.pause_reconnect(resident.as_ref())?);
        // 不是只询问瞬时状态：安装器只能在已确认后台退出后启动。
        match backend.snap(SnapUpdate::Shutdown)? {
            Some(process) => {
                restart_snap = true;
                backend.wait_for_snap(process)?;
            }
            None => backend.xberg(true)?,
        }
        // 包校验和等待退出均由工作线程执行，真正启动前再核实前台没有进入收尾。
        approve_window()
    });

    match (result, reconnect) {
        (Err(error), Some(reconnect)) => {
            if let Err(recover) = backend.recover_background(reconnect, restart_snap) {
                tracing::warn!(event = "update_background_recovery_failed", error = %recover, "安装器未启动，恢复后台失败");
                return Err(format!("{error}。无法恢复后台：{recover}"));
            }
            Err(error)
        }
        (Err(error), None) => Err(error),
        (Ok(()), reconnect) => Ok(reconnect.map(|reconnect| StoppedBackground {
            reconnect,
            restart_snap,
        })),
    }
}

#[cfg(windows)]
struct WindowsUpdate;

#[cfg(windows)]
struct ReconnectPlan {
    was_allowed: bool,
    modules: RunningModules,
}

#[cfg(windows)]
#[derive(Default)]
struct RunningModules {
    scheduled: bool,
    codeagent: bool,
    clipboard: bool,
}

#[cfg(windows)]
impl RunningModules {
    fn capture(
        pid: u32,
        status: impl FnOnce() -> Result<jchtools_welink_forwarding::Status, String>,
        scheduled_pid: impl FnOnce() -> Result<Option<u32>, String>,
        codeagent_pid: impl FnOnce() -> Result<Option<u32>, String>,
        clipboard_attached: impl FnOnce() -> Result<bool, String>,
    ) -> Result<Self, String> {
        // 用户显式开启的采集不能由更新停止后自行重开。
        if status()?.phase.active() {
            return Err("WeLink 黄区转发仍在运行。请先停止转发，再点击「立即安装」。".into());
        }
        Ok(Self {
            scheduled: scheduled_pid()? == Some(pid),
            codeagent: codeagent_pid()? == Some(pid),
            clipboard: clipboard_attached()?,
        })
    }

    fn restore(self, mut activate: impl FnMut(&str) -> Result<(), String>) -> Result<(), String> {
        let mut errors = Vec::new();
        for (enabled, module, label) in [
            (self.scheduled, "scheduled-tasks", "定时任务"),
            (self.codeagent, "codeagent", "CodeAgent"),
            (self.clipboard, "clipboard", "跨机剪贴板接收"),
        ] {
            if enabled {
                if let Err(error) = activate(module) {
                    errors.push(format!("{label}：{error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }
}

#[cfg(windows)]
impl UpdateBackend for WindowsUpdate {
    type SnapProcess = std::os::windows::io::OwnedHandle;
    type Reconnect = ReconnectPlan;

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

    fn pause_reconnect(&self, resident: Option<&Self::SnapProcess>) -> Result<ReconnectPlan, String> {
        use jchtools_foundation::app_exit::ControlEndpoint::Background;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::GetProcessId;

        let mut paused = SNAP_START_PAUSED.lock().map_err(|_| "截图后台启动状态异常")?;
        let was_allowed = jchtools_xberg::xberg_runtime::background_allowed().is_ok();
        // 首次询问时还在启动的后台，也必须在阻止重连后纳入状态快照。
        let started = if resident.is_none() {
            self.snap(SnapUpdate::CanShutdown)?
        } else {
            None
        };
        let modules = if let Some(process) = resident.or(started.as_ref()) {
            // SAFETY: 句柄由截图状态请求核验并在此借用，用于匹配本安装托管的模块。
            let pid = unsafe { GetProcessId(process.as_raw_handle().cast()) };
            if pid == 0 {
                return Err(format!("无法确认截图后台进程：{}", std::io::Error::last_os_error()));
            }
            RunningModules::capture(
                pid,
                || jchtools_welink_forwarding::request(jchtools_welink_forwarding::Action::Status),
                || jchtools_scheduled_tasks::list().map(|state| state.pid.filter(|_| state.running)),
                || jchtools_codeagent::codeagent::status().map(|state| state.pid.filter(|_| state.running)),
                || Background.request("clipboard:attached")?.parse::<bool>()
                    .map_err(|error| format!("无法读取剪贴板接收状态：{error}")),
            )?
        } else {
            RunningModules::default()
        };
        *paused = true;
        Ok(ReconnectPlan { was_allowed, modules })
    }

    fn recover_background(&self, reconnect: ReconnectPlan, restart_snap: bool) -> Result<(), String> {
        {
            let mut paused = SNAP_START_PAUSED.lock().map_err(|_| "截图后台启动状态异常")?;
            *paused = false;
            if reconnect.was_allowed {
                jchtools_xberg::xberg_runtime::resume_background()?;
            }
        }
        if reconnect.was_allowed && restart_snap {
            super::app_exit::restart_snap_after_update()?;
            reconnect.modules.restore(|module| {
                jchtools_foundation::app_exit::ControlEndpoint::Background.activate(module).map(drop)
            })?;
        }
        Ok(())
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

fn install_finished<T>(ui: &AppWindow, result: Result<T, String>, started: impl FnOnce(T)) {
    match result {
        Ok(recovery) => started(recovery),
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
    type Recovery: Send + 'static;

    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()>;
    fn post(
        &self,
        ui: &slint::Weak<AppWindow>,
        apply: impl FnOnce(AppWindow) + Send + 'static,
    ) -> bool;
    fn wait(&self, stopped: &mpsc::Receiver<()>, interval: Duration) -> bool;
    fn status(&self) -> Status;
    fn check(&self) -> Result<Status, String>;
    fn install(&self, version: &str) -> Result<Self::Recovery, String>;
    fn restore_install(&self, recovery: Self::Recovery) -> Result<(), String>;
    // 在原安装线程等待界面退回恢复计划，不阻塞界面，也不再申请新线程。
    fn continue_install(&self, resume: impl FnOnce() + Send + 'static) {
        resume();
    }
    fn paused(&self) -> bool;
    fn stopping(&self) -> bool;
    fn quit(&self, state: &RefCell<State>) -> Result<(), String>;
}

#[derive(Clone, Copy)]
struct NativeRuntime;

impl UpdateRuntime for NativeRuntime {
    type Recovery = NativeRecovery;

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

    fn install(&self, version: &str) -> Result<Self::Recovery, String> {
        start_installer(version)
    }

    fn restore_install(&self, recovery: Self::Recovery) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(recovery) = recovery {
            WindowsUpdate.recover_background(recovery.reconnect, recovery.restart_snap)?;
        }
        #[cfg(not(windows))]
        let () = recovery;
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

fn complete_install<R: UpdateRuntime>(
    ui: slint::Weak<AppWindow>,
    runtime: R,
    result: Result<R::Recovery, String>,
) {
    let (reply, decision) = mpsc::channel();
    let window = runtime.clone();
    runtime.post(&ui, move |ui| {
        install_finished(&ui, result, |recovery| {
            ui.invoke_update_installer_started();
            // 正常退出和整应用退出都不恢复。前台拒绝退出时保持交接门禁直到恢复结束。
            if !ui.get_update_handoff() && !window.stopping() {
                ui.set_update_handoff(true);
                let _ = reply.send(recovery);
            }
        });
    });
    let worker = runtime.clone();
    runtime.continue_install(move || {
        // 回调没有请求恢复（包括窗口已销毁）时，发送端随回调释放。
        let Ok(recovery) = decision.recv() else { return };
        let result = worker.restore_install(recovery);
        if let Err(error) = &result {
            tracing::warn!(event = "update_background_recovery_failed", error = %error, "前台未关闭，恢复后台失败");
        }
        worker.post(&ui, move |ui| {
            ui.set_update_handoff(false);
            if let Err(error) = result {
                install_error(&ui, format!("{} 无法恢复后台：{error}", ui.get_update_error()));
            }
        });
    });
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
            complete_install(ui, runtime, result);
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
        background_running: bool,
        restore_failure: Option<String>,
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
        type Recovery = bool;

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

        fn install(&self, version: &str) -> Result<Self::Recovery, String> {
            let mut inputs = self.inputs.lock().unwrap();
            inputs.installed_version = Some(version.to_owned());
            if let Some(error) = inputs.install_failure.take() {
                return Err(error);
            }
            Ok(std::mem::take(&mut inputs.background_running))
        }

        fn restore_install(&self, recovery: Self::Recovery) -> Result<(), String> {
            let mut inputs = self.inputs.lock().unwrap();
            if let Some(error) = inputs.restore_failure.take() {
                return Err(error);
            }
            inputs.background_running = recovery;
            Ok(())
        }

        fn continue_install(&self, resume: impl FnOnce() + Send + 'static) {
            // 隔离用例在单线程按顺序推进，先投递界面回调，再唤醒原安装任务。
            self.queue.upgrade().unwrap().lock().unwrap().delivery.push_back(Box::new(resume));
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
    fn an_open_installer_does_not_leave_background_stopped_when_the_window_cannot_exit() {
        for busy in [true, false] {
            let page = about();
            let fixture = Fixture::new();
            fixture.inputs().background_running = true;
            fixture.bind(&page, None);
            fixture.settle();

            page.invoke_update_install("2.1".into());
            fixture.run_workers();
            assert!(!fixture.inputs().background_running);
            if busy {
                page.global::<Meeting<'_>>().set_pending(true);
            } else {
                fixture.inputs().quit_failure = Some("前台关闭失败".into());
            }
            fixture.deliver_next();
            assert!(!fixture.inputs().background_running, "恢复不能阻塞主界面");
            fixture.settle();
            assert!(fixture.inputs().background_running);
            assert!(!page.get_update_handoff());
            assert!(page.get_update_error().as_str().contains(if busy {
                "仍有任务"
            } else {
                "前台关闭失败"
            }));
            assert_eq!(fixture.inputs().quit_requests, u32::from(!busy));
        }
    }

    #[test]
    fn failed_exit_restores_background_even_when_no_new_worker_can_start() {
        let page = about();
        let fixture = Fixture::new();
        fixture.inputs().background_running = true;
        fixture.bind(&page, None);
        fixture.settle();

        page.invoke_update_install("2.1".into());
        fixture.run_workers();
        assert!(!fixture.inputs().background_running);
        fixture.inputs().quit_failure = Some("前台无法退出".into());
        fixture.inputs().spawn_error = Some("系统线程资源不足");
        assert!(fixture.deliver_next());
        assert!(!fixture.inputs().background_running, "不能在界面线程恢复后台");
        fixture.settle();
        assert!(fixture.inputs().background_running);
        assert!(!page.get_update_handoff());
        assert!(page.get_update_error().as_str().contains("前台无法退出"));

        fixture.inputs().spawn_error = None;
        page.invoke_update_install("2.1".into());
        fixture.settle();
        assert_eq!(fixture.inputs().quit_requests, 2);
        assert!(!fixture.inputs().background_running);
        assert!(page.get_update_error().is_empty());
    }

    #[test]
    fn recovery_failure_preserves_both_errors_and_releases_install_controls() {
        let page = about();
        let fixture = Fixture::new();
        fixture.inputs().background_running = true;
        fixture.inputs().quit_failure = Some("前台关闭失败".into());
        fixture.inputs().restore_failure = Some("后台连接失败".into());
        fixture.bind(&page, Some("2.1"));
        fixture.run_workers();
        assert!(fixture.deliver_next());
        assert!(page.get_update_handoff());
        fixture.settle();
        let error = page.get_update_error();
        assert!(error.as_str().contains("前台关闭失败"));
        assert!(error.as_str().contains("后台连接失败"));
        assert!(!page.get_update_handoff());
        assert!(!fixture.inputs().background_running);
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
        fixture.inputs().background_running = true;
        fixture.bind(&page, Some("2.1"));
        assert!(page.get_update_handoff());
        fixture.settle();
        assert_eq!(fixture.inputs().installed_version.as_deref(), Some("2.1"));
        assert_eq!(fixture.inputs().quit_requests, 1);
        assert!(!fixture.inputs().background_running, "正常退出时不能重新启动后台");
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
            PauseReconnect(bool),
            RecoverBackground(bool, bool),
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
            type Reconnect = bool;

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

            fn pause_reconnect(&self, _: Option<&u32>) -> Result<bool, String> {
                match self.next() {
                    Step::PauseReconnect(was_allowed) => Ok(was_allowed),
                    step => panic!("不能在 {step:?} 时暂停重连"),
                }
            }

            fn recover_background(&self, was_allowed: bool, restart_snap: bool) -> Result<(), String> {
                match self.next() {
                    Step::RecoverBackground(expected_allowed, expected_snap) => {
                        assert_eq!((was_allowed, restart_snap), (expected_allowed, expected_snap));
                        Ok(())
                    }
                    step => panic!("不能在 {step:?} 时恢复后台"),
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
            use Step::{Launch, PauseReconnect, RecoverBackground, Snap, Wait, Xberg};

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
                        PauseReconnect(false),
                        Snap(Shutdown, Ok(None)),
                        Xberg(true, Ok(())),
                        Launch(Err("无法打开安装器")),
                        RecoverBackground(false, false),
                    ],
                    "无法打开安装器",
                ),
            ] {
                let backend = Backend::new(steps);
                let version = page.get_update_view().version;
                request_install(&page, version.as_str(), false, || true, |_| Ok(()));
                assert!(page.get_update_handoff() && page.get_update_error().is_empty());
                install_finished(&page, take_over(&backend, "2.1", || Ok(())), |_| {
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
                PauseReconnect(true),
                Snap(Shutdown, Ok(Some(11))),
                Wait(11, windows_sys::Win32::Foundation::WAIT_OBJECT_0),
                Launch(Ok(())),
            ]);
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            let quit = Cell::new(false);
            install_finished(&page, take_over(&backend, "2.1", || Ok(())), |_| {
                installer_started(&page, false, || true, || {
                    quit.set(true);
                    Ok(())
                });
            });
            backend.assert_finished();
            assert!(quit.get() && page.get_update_error().is_empty());
        }

        #[test]
        fn late_frontend_activity_blocks_launch_after_the_background_has_approved() {
            let page = about();
            present(&page, Status::Ready("2.1".into()));
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            let backend = Backend::new([
                Step::Snap(SnapUpdate::CanShutdown, Ok(Some(10))),
                Step::PauseReconnect(true),
                Step::Snap(SnapUpdate::Shutdown, Ok(Some(10))),
                Step::Wait(10, windows_sys::Win32::Foundation::WAIT_OBJECT_0),
                Step::RecoverBackground(true, true),
            ]);
            let approved = Cell::new(false);
            install_finished(
                &page,
                take_over(&backend, "2.1", || {
                    if approved.replace(true) {
                        Err("主界面开始收尾，请稍后重试".into())
                    } else {
                        Ok(())
                    }
                }),
                |_| panic!("前台尚未安全退出，不能打开安装器"),
            );
            backend.assert_finished();
            assert!(!page.get_update_handoff());
            assert_eq!(page.get_update_view().version.as_str(), "2.1");
            assert!(page.get_update_error().as_str().contains("主界面开始收尾"));
        }

        #[test]
        fn refusing_to_stop_background_leaves_the_installer_unopened() {
            let page = about();
            present(&page, Status::Ready("2.1".into()));
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            let backend = Backend::new([
                Step::Snap(SnapUpdate::CanShutdown, Ok(Some(11))),
                Step::PauseReconnect(true),
                Step::Snap(SnapUpdate::Shutdown, Err("截图后台刚开始处理任务")),
                Step::RecoverBackground(true, false),
            ]);
            install_finished(&page, take_over(&backend, "2.1", || Ok(())), |_| {
                panic!("后台拒绝退出时不能交接安装");
            });
            backend.assert_finished();
            assert!(!page.get_update_handoff());
            assert_eq!(page.get_update_view().version.as_str(), "2.1");
            let error = page.get_update_error();
            assert!(error.as_str().contains("截图后台刚开始处理任务"));
            assert!(!error.as_str().contains("安装器已打开"));
        }

        #[test]
        fn only_the_owned_previous_automatic_modules_are_restored() {
            let running = RunningModules::capture(
                12,
                || Ok(jchtools_welink_forwarding::Status::default()),
                || Ok(Some(12)),
                || Ok(Some(21)),
                || Ok(true),
            ).unwrap();
            let mut restored = Vec::new();
            let error = running.restore(|module| {
                restored.push(module.to_owned());
                if module == "scheduled-tasks" {
                    Err("服务启动失败".into())
                } else {
                    Ok(())
                }
            }).unwrap_err();
            assert_eq!(restored, ["scheduled-tasks", "clipboard"]);
            assert!(error.contains("定时任务：服务启动失败"));
        }

        #[test]
        fn manually_started_welink_collection_is_not_stopped_for_update() {
            let error = RunningModules::capture(
                12,
                || Ok(jchtools_welink_forwarding::Status {
                    phase: jchtools_welink_forwarding::Phase::Running,
                    ..Default::default()
                }),
                || panic!("采集期间不能准备关停"),
                || panic!("采集期间不能准备关停"),
                || panic!("采集期间不能准备关停"),
            ).err().expect("手动开启的采集不能随更新退出");
            assert!(error.contains("请先停止转发"));
        }

        #[test]
        fn failed_installer_launch_restores_the_previous_resident_and_allows_retry() {
            use SnapUpdate::{CanShutdown, Shutdown};
            use Step::{Launch, PauseReconnect, RecoverBackground, Snap, Wait};

            let page = about();
            present(&page, Status::Ready("2.1".into()));
            let stopped = || [
                Snap(CanShutdown, Ok(Some(10))),
                PauseReconnect(true),
                Snap(Shutdown, Ok(Some(10))),
                Wait(10, windows_sys::Win32::Foundation::WAIT_OBJECT_0),
            ];
            let failed = Backend::new(stopped().into_iter().chain([
                Launch(Err("启动被拒绝")),
                RecoverBackground(true, true),
            ]));
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            install_finished(&page, take_over(&failed, "2.1", || Ok(())), |_| {
                panic!("未启动安装器，不能退出工具箱")
            });
            failed.assert_finished();
            assert!(!page.get_update_handoff());
            assert_eq!(page.get_update_view().version.as_str(), "2.1");
            assert!(page.get_update_error().as_str().contains("启动被拒绝"));

            let retry = Backend::new(stopped().into_iter().chain([Launch(Ok(()))]));
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            let installed = Cell::new(false);
            install_finished(&page, take_over(&retry, "2.1", || Ok(())), |_| installed.set(true));
            retry.assert_finished();
            assert!(installed.get() && page.get_update_error().is_empty());
        }

        #[test]
        fn failed_background_shutdown_releases_handoff_without_quitting_the_gui() {
            use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_TIMEOUT};
            use SnapUpdate::{CanShutdown, Shutdown};
            use Step::{Launch, PauseReconnect, RecoverBackground, Snap, Wait, Xberg};

            let page = about();
            for (shutdown, restart_snap, reason) in [
                (
                    vec![Snap(Shutdown, Err("截图后台拒绝退出"))],
                    false,
                    "截图后台拒绝退出",
                ),
                (
                    vec![Snap(Shutdown, Ok(Some(22))), Wait(22, WAIT_TIMEOUT)],
                    true,
                    "未在等待时间内退出",
                ),
                (
                    vec![Snap(Shutdown, Ok(Some(22))), Wait(22, WAIT_FAILED)],
                    true,
                    "无法等待截图后台退出：句柄等待失败",
                ),
                (
                    vec![Snap(Shutdown, Ok(None)), Xberg(true, Err("共享后台拒绝退出"))],
                    false,
                    "共享后台拒绝退出",
                ),
            ] {
                let backend = Backend::new(
                    [Snap(CanShutdown, Ok(Some(11))), PauseReconnect(true)]
                        .into_iter()
                        .chain(shutdown)
                        .chain([RecoverBackground(true, restart_snap)]),
                );
                request_install(&page, "2.1", false, || true, |_| Ok(()));
                assert!(page.get_update_handoff());
                install_finished(&page, take_over(&backend, "2.1", || Ok(())), |_| {
                    panic!("后台尚未安全退出，不能关闭工具箱")
                });
                backend.assert_finished();
                assert!(!page.get_update_handoff());
                let error = page.get_update_error();
                assert!(error.as_str().contains(reason));
                assert!(!error.as_str().contains("关闭安装器"));
            }

            let backend = Backend::new([
                Snap(CanShutdown, Ok(None)),
                Xberg(false, Ok(())),
                PauseReconnect(true),
                Snap(Shutdown, Ok(None)),
                Xberg(true, Ok(())),
                Launch(Ok(())),
            ]);
            request_install(&page, "2.1", false, || true, |_| Ok(()));
            install_finished(&page, take_over(&backend, "2.1", || Ok(())), |_| {
                installer_started(&page, false, || true, || Err("事件循环已失效".into()));
            });
            backend.assert_finished();
            assert!(!page.get_update_handoff());
            assert!(page.get_update_error().as_str().contains("工具箱无法关闭：事件循环已失效"));
        }
    }
}
