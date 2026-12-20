//! 系统压力记录：仅在页面可见时观察，手动操作独立于观察生命周期。
use super::welink_forwarding::{PageDelivery, PageRuntime, SlintPage};
use super::{mpsc, AppWindow, ComponentHandle, Duration, PageKey, Rc, RefCell};
use jchtools_system_pressure::{self as pressure, Snapshot};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
};

struct Observation {
    _visible: Arc<()>,
    _stop: mpsc::Sender<()>,
}

impl PressureObserver {
    fn visibility(
        &self,
        view: &impl PressureView,
        visible: bool,
    ) -> Option<(Weak<()>, mpsc::Receiver<()>)> {
        if visible != (view.screen() == PageKey::SystemPressure) {
            return None;
        }
        let mut observation = self.observation.borrow_mut();
        if !visible {
            *observation = None;
            return None;
        }
        if observation.is_some() {
            return None;
        }
        let (stop, receiver) = mpsc::channel();
        let visible = Arc::new(());
        let worker_visible = Arc::downgrade(&visible);
        *observation = Some(Observation {
            _visible: visible,
            _stop: stop,
        });
        drop(observation);
        view.set_status("正在查询实际运行状态…");
        Some((worker_visible, receiver))
    }

    fn update_visibility<V, R>(
        &self,
        view: &V,
        visible: bool,
        runtime: &R,
        backend: impl Backend,
        mut wait: impl FnMut(&mpsc::Receiver<()>) -> bool + Send + 'static,
    ) where
        V: PressureView,
        R: PageRuntime<V>,
        R::Delivery: ObservationDelivery<V>,
    {
        let Some((visible, stop)) = self.visibility(view, visible) else {
            return;
        };
        let state = Arc::clone(&self.state);
        let delivery = runtime.delivery(view);
        runtime.worker(move || {
            observe(
                &visible,
                &state,
                || backend.output_path(),
                || backend.status(),
                || wait(&stop),
                |sample| {
                    let (visible, state) = (visible.clone(), state.clone());
                    delivery.post_sample(move |view| state.apply(view, &visible, &sample))
                },
            );
        });
    }
}

#[derive(Default)]
pub(super) struct PressureObserver {
    observation: RefCell<Option<Observation>>,
    state: Arc<ActionState>,
}

#[derive(Default)]
struct ActionState {
    revision: AtomicU64,
    command_error: Mutex<Option<String>>,
}

#[derive(Clone, Copy)]
enum Command {
    Start,
    Stop,
}

trait Backend: Send + 'static {
    fn output_path(&self) -> PathBuf;
    fn status(&self) -> Result<Snapshot, String>;
    fn start(&self) -> Result<Snapshot, String>;
    fn stop(&self) -> Result<Snapshot, String>;
}

#[derive(Clone, Copy)]
struct System;

impl Backend for System {
    fn output_path(&self) -> PathBuf {
        pressure::output_path()
    }

    fn status(&self) -> Result<Snapshot, String> {
        pressure::status()
    }

    fn start(&self) -> Result<Snapshot, String> {
        pressure::start()
    }

    fn stop(&self) -> Result<Snapshot, String> {
        pressure::stop()
    }
}

trait ObservationDelivery<V> {
    fn post_sample(&self, update: impl FnOnce(&V) + Send + 'static) -> bool;
}

impl ObservationDelivery<AppWindow> for slint::Weak<AppWindow> {
    fn post_sample(&self, update: impl FnOnce(&AppWindow) + Send + 'static) -> bool {
        self.upgrade_in_event_loop(move |view| update(&view))
            .is_ok()
    }
}

struct Sample {
    revision: u64,
    path: Option<PathBuf>,
    result: Result<Snapshot, String>,
}

fn observe(
    visible: &Weak<()>,
    state: &ActionState,
    output_path: impl FnOnce() -> PathBuf,
    mut status: impl FnMut() -> Result<Snapshot, String>,
    mut wait: impl FnMut() -> bool,
    mut post: impl FnMut(Sample) -> bool,
) {
    if visible.strong_count() == 0 {
        return;
    }
    let mut path = Some(output_path());
    while visible.strong_count() != 0 {
        let sample = Sample {
            revision: state.revision.load(Ordering::Relaxed),
            path: path.take(),
            result: status(),
        };
        if !post(sample) || !wait() {
            return;
        }
    }
}

trait PressureView {
    fn screen(&self) -> PageKey;
    fn path(&self) -> slint::SharedString;
    fn set_path(&self, path: &Path);
    fn pending(&self) -> bool;
    fn set_pending(&self, pending: bool);
    fn set_error(&self, error: String);
    fn set_running(&self, running: bool);
    fn set_status(&self, status: &str);

    fn show(&self, running: Option<bool>, status: &str, error: String) {
        if let Some(running) = running {
            self.set_running(running);
        }
        self.set_status(status);
        self.set_error(error);
    }
}

impl PressureView for AppWindow {
    fn screen(&self) -> PageKey {
        self.get_active_page()
    }

    fn path(&self) -> slint::SharedString {
        self.get_system_pressure_path()
    }

    fn set_path(&self, path: &Path) {
        self.set_system_pressure_path(path.display().to_string().into());
    }

    fn pending(&self) -> bool {
        self.get_system_pressure_pending()
    }

    fn set_pending(&self, pending: bool) {
        self.set_system_pressure_pending(pending);
    }

    fn set_error(&self, error: String) {
        self.set_system_pressure_error(error.into());
    }

    fn set_running(&self, running: bool) {
        self.set_system_pressure_running(running);
    }

    fn set_status(&self, status: &str) {
        self.set_system_pressure_status(status.into());
    }
}

impl ActionState {
    fn begin(&self, view: &impl PressureView) -> Option<bool> {
        if view.pending() {
            return None;
        }
        view.set_error(String::new());
        view.set_pending(true);
        *self
            .command_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.revision.fetch_add(1, Ordering::Relaxed);
        Some(view.path().is_empty())
    }

    fn finish(
        &self,
        view: &impl PressureView,
        path: Option<&Path>,
        result: &Result<Snapshot, String>,
    ) {
        // 命令终态不以页面可见为条件；拒绝操作期间取到的旧状态。
        self.revision.fetch_add(1, Ordering::Relaxed);
        view.set_pending(false);
        if let Some(path) = path {
            if view.path().is_empty() {
                view.set_path(path);
            }
        }
        if let Err(error) = result {
            let text = format!("{}：{}", view.path(), error);
            *self
                .command_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text.clone());
            view.set_error(text);
        } else {
            *self
                .command_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            apply_status(view, result, None);
        }
    }

    fn apply(&self, view: &impl PressureView, visible: &Weak<()>, sample: &Sample) {
        if view.screen() != PageKey::SystemPressure || visible.strong_count() == 0 {
            return;
        }
        if let Some(path) = &sample.path {
            view.set_path(path);
        }
        if !view.pending() && self.revision.load(Ordering::Relaxed) == sample.revision {
            let error = self
                .command_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_status(view, &sample.result, error.as_deref());
        }
    }
}

fn apply_status(
    view: &impl PressureView,
    result: &Result<Snapshot, String>,
    command_error: Option<&str>,
) {
    let feedback = |current: Option<&str>| match (command_error, current) {
        (Some(previous), Some(reason)) => format!("{previous}\n当前状态：{reason}"),
        (Some(previous), None) => previous.to_owned(),
        (None, Some(reason)) => format!("{}：{reason}", view.path()),
        (None, None) => String::new(),
    };
    match result {
        Ok(snapshot) => {
            let status = match (snapshot.running, snapshot.error.is_some()) {
                (true, false) => "正在记录 · 独立后台运行中",
                (true, true) => "记录异常 · 独立后台仍在运行",
                (false, false) => "未运行 · 记录已停止",
                (false, true) => "记录已停止 · 请查看错误",
            };
            view.show(
                Some(snapshot.running),
                status,
                feedback(snapshot.error.as_deref()),
            );
        }
        Err(error) => view.show(None, "无法确认实际运行状态", feedback(Some(error))),
    }
}

fn send_action<V: PressureView>(
    view: &V,
    state: &Arc<ActionState>,
    command: Command,
    runtime: &impl PageRuntime<V>,
    backend: impl Backend,
) {
    let Some(needs_path) = state.begin(view) else {
        return;
    };
    let state = Arc::clone(state);
    let delivery = runtime.delivery(view);
    runtime.worker(move || {
        let path = needs_path.then(|| backend.output_path());
        let result = match command {
            Command::Start => backend.start(),
            Command::Stop => backend.stop(),
        };
        delivery.post(move |view| state.finish(view, path.as_deref(), &result));
    });
}

pub(super) fn wire_system_pressure(ui: &AppWindow) -> Rc<PressureObserver> {
    pressure_controller(ui, SlintPage, System)
}

fn pressure_controller<R>(
    ui: &AppWindow,
    runtime: R,
    backend: impl Backend + Clone,
) -> Rc<PressureObserver>
where
    R: PageRuntime<AppWindow>,
    R::Delivery: ObservationDelivery<AppWindow>,
{
    let observer = Rc::new(PressureObserver::default());
    let action = {
        let weak = ui.as_weak();
        let state = observer.state.clone();
        let runtime = runtime.clone();
        let backend = backend.clone();
        move |command| {
            if let Some(ui) = weak.upgrade() {
                send_action(&ui, &state, command, &runtime, backend.clone());
            }
        }
    };
    let start = action.clone();
    ui.on_system_pressure_start(move || start(Command::Start));
    ui.on_system_pressure_stop(move || action(Command::Stop));
    let visibility = {
        let weak = ui.as_weak();
        let observer = Rc::downgrade(&observer);
        move |visible: bool| {
            let (Some(ui), Some(observer)) = (weak.upgrade(), observer.upgrade()) else {
                return;
            };
            observer.update_visibility(&ui, visible, &runtime, backend.clone(), |stop| {
                // 释放发送端会立即唤醒观察线程，不影响独立采集进程。
                stop.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout)
            });
        }
    };
    visibility(ui.get_active_page() == PageKey::SystemPressure);
    ui.on_pressure_visible_changed(visibility);
    observer
}

#[cfg(test)]
mod tests {
    use super::super::{model_fixture::model, welink_forwarding::page_test::MemoryRuntime};
    use super::*;
    use std::cell::Cell;

    fn feedback(view: &AppWindow) -> (String, String) {
        (
            view.get_system_pressure_status().to_string(),
            view.get_system_pressure_error().to_string(),
        )
    }

    fn snapshot(running: bool, error: Option<&str>) -> Result<Snapshot, String> {
        Ok(Snapshot {
            running,
            error: error.map(str::to_owned),
        })
    }

    impl ObservationDelivery<AppWindow> for MemoryRuntime<AppWindow> {
        fn post_sample(&self, update: impl FnOnce(&AppWindow) + Send + 'static) -> bool {
            self.post(update);
            true
        }
    }

    #[derive(Clone, Copy)]
    struct Source {
        path: Option<&'static str>,
        sample: Option<bool>,
    }

    impl Backend for Source {
        fn output_path(&self) -> PathBuf {
            self.path.expect("已知输出位置，无须重查").into()
        }

        fn status(&self) -> Result<Snapshot, String> {
            snapshot(self.sample.expect("过期观察不得读取后台"), None)
        }

        fn start(&self) -> Result<Snapshot, String> {
            snapshot(true, Some("文件占用"))
        }

        fn stop(&self) -> Result<Snapshot, String> {
            snapshot(false, None)
        }
    }

    #[test]
    fn polling_cannot_overwrite_command_progress_or_publish_an_old_sample() {
        let view = model();
        view.set_active_page(PageKey::SystemPressure);
        let state = ActionState::default();
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        view.set_system_pressure_status("最近一次查询成功".into());
        let mut old = Sample {
            revision: 0,
            path: Some("pressure.csv".into()),
            result: snapshot(false, None),
        };

        assert_eq!(state.begin(&view), Some(true));
        assert!(state.begin(&view).is_none(), "正在处理时不要重复启停");
        state.apply(&view, &visible, &old);
        assert_eq!(view.path().as_str(), "pressure.csv");
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "最近一次查询成功",
            "只更新路径，不覆盖命令状态"
        );

        view.set_active_page(PageKey::Organizer);
        state.finish(&view, Some(Path::new("other.csv")), &snapshot(true, None));
        assert!(!view.pending());
        assert!(view.get_system_pressure_running(), "切页也应接收命令终态");
        assert_eq!(view.path().as_str(), "pressure.csv");
        view.set_active_page(PageKey::SystemPressure);
        state.apply(&view, &visible, &old);
        assert!(
            view.get_system_pressure_running(),
            "操作前采样不能覆盖操作后状态"
        );

        old.revision = state.revision.load(Ordering::Relaxed);
        old.path = None;
        view.set_active_page(PageKey::Organizer);
        state.apply(&view, &visible, &old);
        assert!(view.get_system_pressure_running(), "切页后不消费观察结果");
        view.set_active_page(PageKey::SystemPressure);
        drop(active);
        state.apply(&view, &visible, &old);
        assert!(
            view.get_system_pressure_running(),
            "重开页面也不消费旧观察者的结果"
        );
    }

    #[test]
    fn failed_command_keeps_error_while_actual_status_remains_live() {
        let view = model();
        view.set_active_page(PageKey::SystemPressure);
        let state = ActionState::default();
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        view.set_system_pressure_running(false);
        view.set_system_pressure_status("未运行 · 记录已停止".into());

        assert_eq!(state.begin(&view), Some(true));
        state.finish(
            &view,
            Some(Path::new("pressure.csv")),
            &Err("退出通信失败".into()),
        );
        assert!(!view.pending());
        assert!(!view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "未运行 · 记录已停止".into(),
                "pressure.csv：退出通信失败".into()
            ),
            "命令失败只保留错误文案，实际状态不被改写"
        );

        let observe = |result| {
            state.apply(
                &view,
                &visible,
                &Sample {
                    revision: state.revision.load(Ordering::Relaxed),
                    path: None,
                    result,
                },
            )
        };
        observe(snapshot(true, None));
        assert!(view.get_system_pressure_running(), "实际已启动时按钮可停止");
        assert_eq!(
            feedback(&view),
            (
                "正在记录 · 独立后台运行中".into(),
                "pressure.csv：退出通信失败".into()
            ),
            "后续观察更新实际状态但保留命令错误"
        );
        observe(snapshot(false, Some("文件占用")));
        assert!(!view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "记录已停止 · 请查看错误".into(),
                "pressure.csv：退出通信失败\n当前状态：文件占用".into()
            )
        );

        assert_eq!(
            state.begin(&view),
            Some(false),
            "已知输出路径，无需重新获取"
        );
        assert!(view.pending());
        assert_eq!(
            view.get_system_pressure_error().as_str(),
            "",
            "下一次操作清除上次命令错误"
        );
        state.finish(&view, None, &snapshot(false, None));
        assert_eq!(
            feedback(&view),
            ("未运行 · 记录已停止".into(), String::new())
        );
        observe(snapshot(true, Some("异常退出")));
        assert!(view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "记录异常 · 独立后台仍在运行".into(),
                "pressure.csv：异常退出".into()
            ),
            "命令成功后观察到的实际错误正常显示"
        );
        observe(snapshot(false, None));
        assert_eq!(
            feedback(&view),
            ("未运行 · 记录已停止".into(), String::new())
        );
    }

    #[test]
    fn commands_finish_even_without_visible_page_and_keep_the_known_output_path() {
        let view = model();
        let runtime = MemoryRuntime::default();
        let _observer = pressure_controller(
            &view,
            runtime.clone(),
            Source {
                path: Some("pressure.csv"),
                sample: None,
            },
        );
        assert!(!runtime.run_one(), "普通启动不查询或启动记录");
        view.set_active_page(PageKey::SystemPressure);
        view.invoke_system_pressure_start();
        view.invoke_system_pressure_stop();
        view.set_active_page(PageKey::Organizer);
        assert!(runtime.run_one());
        assert!(!runtime.run_one(), "挂起的启动请求不能被重复操作打断");
        assert!(view.pending() && !view.get_system_pressure_running());
        assert!(runtime.display_one(&view));
        assert!(!view.pending());
        assert!(view.get_system_pressure_running());
        assert_eq!(view.path().as_str(), "pressure.csv");
        assert_eq!(
            view.get_system_pressure_error().as_str(),
            "pressure.csv：文件占用"
        );

        view.set_active_page(PageKey::SystemPressure);
        view.invoke_system_pressure_stop();
        view.set_active_page(PageKey::Organizer);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&view));
        assert!(!view.pending() && !view.get_system_pressure_running());
        assert_eq!(view.path().as_str(), "pressure.csv");
        assert_eq!(
            feedback(&view),
            ("未运行 · 记录已停止".into(), String::new())
        );
    }

    #[test]
    fn restarting_observation_discards_queued_work_and_prevents_stale_display() {
        let view = model();
        let observer = PressureObserver::default();
        let runtime = MemoryRuntime::default();
        let set_visible = |visible, path, sample| {
            view.set_active_page(if visible {
                PageKey::SystemPressure
            } else {
                PageKey::Organizer
            });
            observer
                .update_visibility(&view, visible, &runtime, Source { path, sample }, |_| false);
        };

        set_visible(true, None, None);
        set_visible(false, None, None);
        set_visible(true, Some("previous.csv"), Some(false));
        assert!(runtime.run_one());
        assert!(!runtime.display_one(&view));
        assert!(runtime.run_one());

        set_visible(false, None, None);
        set_visible(true, Some("current.csv"), Some(true));
        assert!(runtime.display_one(&view));
        assert!(view.path().is_empty());
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "正在查询实际运行状态…"
        );
        assert!(runtime.run_one());
        assert!(runtime.display_one(&view));
        assert!(view.get_system_pressure_running());
        assert_eq!(view.path().as_str(), "current.csv");
    }

    #[test]
    fn changing_pages_closes_only_the_current_observer() {
        let observer = PressureObserver::default();
        let view = model();
        assert!(observer.visibility(&view, true).is_none());
        view.set_active_page(PageKey::SystemPressure);
        let (active, stop) = observer.visibility(&view, true).unwrap();
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "正在查询实际运行状态…"
        );
        observer.state.apply(
            &view,
            &active,
            &Sample {
                revision: 0,
                path: None,
                result: snapshot(true, None),
            },
        );
        assert!(
            observer.visibility(&view, true).is_none(),
            "重复通知不得启动第二个观察者"
        );
        assert!(observer.visibility(&view, false).is_none());
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "正在记录 · 独立后台运行中",
            "重复通知不可覆盖已得到的状态"
        );
        assert!(active.upgrade().is_some(), "过期通知不能停止当前观察");
        assert_eq!(stop.try_recv(), Err(mpsc::TryRecvError::Empty));

        view.set_active_page(PageKey::Organizer);
        assert!(observer.visibility(&view, false).is_none());
        assert!(active.upgrade().is_none());
        assert_eq!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        view.set_active_page(PageKey::SystemPressure);
        let (returned, _) = observer.visibility(&view, true).unwrap();
        assert!(returned.upgrade().is_some());
        assert!(active.upgrade().is_none());
    }

    #[test]
    fn observer_sends_the_path_once_and_stops_when_the_page_is_dropped() {
        let state = ActionState::default();
        let mut active = Some(Arc::new(()));
        let visible = Arc::downgrade(active.as_ref().unwrap());
        let mut samples = Vec::new();
        observe(
            &visible,
            &state,
            || "pressure.csv".into(),
            || snapshot(true, None),
            || {
                if state.revision.fetch_add(1, Ordering::Relaxed) == 1 {
                    active.take();
                }
                true
            },
            |sample| {
                samples.push(sample);
                true
            },
        );
        assert_eq!(
            samples
                .iter()
                .map(|s| (s.revision, s.path.as_deref()))
                .collect::<Vec<_>>(),
            [(0, Some(Path::new("pressure.csv"))), (1, None)]
        );
        observe(
            &visible,
            &state,
            || panic!("已离开页面"),
            || panic!("不可再采样"),
            || true,
            |_| true,
        );
    }

    #[test]
    fn observer_does_not_repeat_after_delivery_failure_or_close_signal() {
        for delivered in [false, true] {
            let state = ActionState::default();
            let active = Arc::new(());
            let visible = Arc::downgrade(&active);
            let reads = Cell::new(0);
            observe(
                &visible,
                &state,
                || "pressure.csv".into(),
                || {
                    assert_eq!(reads.replace(1), 0, "关闭后不能继续访问后台");
                    Err("读取失败".into())
                },
                || {
                    assert!(delivered, "无法投递时不等待");
                    false
                },
                |sample| {
                    assert_eq!(sample.result.unwrap_err(), "读取失败");
                    delivered
                },
            );
        }
    }
}
