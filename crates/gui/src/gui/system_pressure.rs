//! 系统压力记录：仅在页面可见时观察，手动操作独立于观察生命周期。
use super::welink_forwarding::{PageDelivery, PageRuntime, SlintPage};
use super::{mpsc, AppWindow, ComponentHandle, Duration, Rc, RefCell};
use jchtools_system_pressure::{self as pressure, Snapshot};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError, Weak,
    },
};

const SCREEN: i32 = 10;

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
        if visible != (view.screen() == SCREEN) {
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
    error: Mutex<Option<String>>,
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
    fn screen(&self) -> i32;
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
    fn screen(&self) -> i32 {
        self.get_screen()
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
        let mut error = self.error.lock().unwrap_or_else(PoisonError::into_inner);
        *error = result.as_ref().err().cloned();
        apply_status(view, result, error.as_deref());
    }

    fn apply(&self, view: &impl PressureView, visible: &Weak<()>, sample: &Sample) {
        if view.screen() != SCREEN || visible.strong_count() == 0 {
            return;
        }
        if let Some(path) = &sample.path {
            view.set_path(path);
        }
        if !view.pending() && self.revision.load(Ordering::Relaxed) == sample.revision {
            let error = self.error.lock().unwrap_or_else(PoisonError::into_inner);
            apply_status(view, &sample.result, error.as_deref());
        }
    }
}

fn apply_status(
    view: &impl PressureView,
    result: &Result<Snapshot, String>,
    action_error: Option<&str>,
) {
    let path = view.path();
    match result {
        Ok(snapshot) => {
            let status = match (snapshot.running, snapshot.error.is_some()) {
                (true, false) => "正在记录 · 独立后台运行中",
                (true, true) => "记录异常 · 独立后台仍在运行",
                (false, false) => "未运行 · 记录已停止",
                (false, true) => "记录已停止 · 请查看错误",
            };
            let error = snapshot.error.as_deref().or(action_error);
            view.show(
                Some(snapshot.running),
                status,
                error.map_or_else(String::new, |error| format!("{path}：{error}")),
            );
        }
        Err(error) => view.show(None, "无法确认实际运行状态", format!("{path}：{error}")),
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
    visibility(ui.get_screen() == SCREEN);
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
        view.set_screen(SCREEN);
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

        view.set_screen(0);
        state.finish(&view, Some(Path::new("other.csv")), &snapshot(true, None));
        assert!(!view.pending());
        assert!(view.get_system_pressure_running(), "切页也应接收命令终态");
        assert_eq!(view.path().as_str(), "pressure.csv");
        view.set_screen(SCREEN);
        state.apply(&view, &visible, &old);
        assert!(
            view.get_system_pressure_running(),
            "操作前采样不能覆盖操作后状态"
        );

        old.revision = state.revision.load(Ordering::Relaxed);
        old.path = None;
        view.set_screen(0);
        state.apply(&view, &visible, &old);
        assert!(view.get_system_pressure_running(), "切页后不消费观察结果");
        view.set_screen(SCREEN);
        drop(active);
        state.apply(&view, &visible, &old);
        assert!(
            view.get_system_pressure_running(),
            "重开页面也不消费旧观察者的结果"
        );
    }

    #[test]
    fn failed_command_survives_polling_until_superseded() {
        let view = model();
        view.set_screen(SCREEN);
        let state = ActionState::default();
        let active = Arc::new(());
        let visible = Arc::downgrade(&active);
        view.set_system_pressure_running(true);

        assert_eq!(state.begin(&view), Some(true));
        state.finish(
            &view,
            Some(Path::new("pressure.csv")),
            &Err("不能停止".into()),
        );
        assert!(
            view.get_system_pressure_running(),
            "未知状态下保持最近确认的启停状态"
        );
        assert_eq!(
            feedback(&view),
            (
                "无法确认实际运行状态".into(),
                "pressure.csv：不能停止".into()
            )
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
        assert_eq!(
            feedback(&view),
            (
                "正在记录 · 独立后台运行中".into(),
                "pressure.csv：不能停止".into()
            )
        );
        observe(snapshot(true, Some("文件占用")));
        assert_eq!(
            feedback(&view),
            (
                "记录异常 · 独立后台仍在运行".into(),
                "pressure.csv：文件占用".into()
            )
        );
        observe(snapshot(false, Some("异常退出")));
        assert!(!view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "记录已停止 · 请查看错误".into(),
                "pressure.csv：异常退出".into()
            )
        );

        assert_eq!(state.begin(&view), Some(false));
        assert!(view.get_system_pressure_error().is_empty());
        state.finish(&view, None, &snapshot(false, None));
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
        view.set_screen(SCREEN);
        view.invoke_system_pressure_start();
        view.invoke_system_pressure_stop();
        view.set_screen(0);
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

        view.set_screen(SCREEN);
        view.invoke_system_pressure_stop();
        view.set_screen(0);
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
            view.set_screen(if visible { SCREEN } else { 0 });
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
        view.set_screen(SCREEN);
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

        view.set_screen(0);
        assert!(observer.visibility(&view, false).is_none());
        assert!(active.upgrade().is_none());
        assert_eq!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        view.set_screen(SCREEN);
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
