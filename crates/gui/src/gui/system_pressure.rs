//! 系统压力记录：仅在页面可见时观察，手动操作独立于观察生命周期。
use super::welink_forwarding::{PageDelivery, PageRuntime, SlintPage};
use super::{mpsc, AppWindow, ComponentHandle, Duration, PageKey, Rc, RefCell};
use jchtools_system_pressure::{self as pressure, Snapshot};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Weak,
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
    fn status(&self) -> Result<Snapshot, String>;
    fn start(&self) -> Result<Snapshot, String>;
    fn stop(&self) -> Result<Snapshot, String>;
}

#[derive(Clone, Copy)]
struct System;

impl Backend for System {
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
    result: Result<Snapshot, String>,
}

fn observe(
    visible: &Weak<()>,
    state: &ActionState,
    mut status: impl FnMut() -> Result<Snapshot, String>,
    mut wait: impl FnMut() -> bool,
    mut post: impl FnMut(Sample) -> bool,
) {
    while visible.strong_count() != 0 {
        let sample = Sample {
            revision: state.revision.load(Ordering::Relaxed),
            result: status(),
        };
        if !post(sample) || !wait() {
            return;
        }
    }
}

trait PressureView {
    fn screen(&self) -> PageKey;
    fn set_path(&self, path: &str);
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

    fn set_path(&self, path: &str) {
        self.set_system_pressure_path(path.into());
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
    fn begin(&self, view: &impl PressureView) -> bool {
        if view.pending() {
            return false;
        }
        view.set_error(String::new());
        view.set_pending(true);
        *self
            .command_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.revision.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn finish(&self, view: &impl PressureView, result: &Result<Snapshot, String>) {
        // 命令终态不以页面可见为条件；拒绝操作期间取到的旧状态。
        self.revision.fetch_add(1, Ordering::Relaxed);
        view.set_pending(false);
        if let Err(error) = result {
            *self
                .command_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.clone());
            view.set_error(error.clone());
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
        (None, Some(reason)) => reason.to_owned(),
        (None, None) => String::new(),
    };
    match result {
        Ok(snapshot) => {
            if let Some(path) = &snapshot.output_path {
                view.set_path(path);
            }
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
    if !state.begin(view) {
        return;
    }
    let state = Arc::clone(state);
    let delivery = runtime.delivery(view);
    runtime.worker(move || {
        let result = match command {
            Command::Start => backend.start(),
            Command::Stop => backend.stop(),
        };
        delivery.post(move |view| state.finish(view, &result));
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

    fn snapshot(running: bool, error: Option<&str>, path: &str) -> Result<Snapshot, String> {
        Ok(Snapshot {
            running,
            error: error.map(str::to_owned),
            output_path: Some(path.into()),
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
        fn status(&self) -> Result<Snapshot, String> {
            snapshot(
                self.sample.expect("过期观察不得读取后台"),
                None,
                self.path.expect("后台应返回输出位置"),
            )
        }

        fn start(&self) -> Result<Snapshot, String> {
            snapshot(true, Some("pressure.csv 被占用"), "pressure.csv")
        }

        fn stop(&self) -> Result<Snapshot, String> {
            snapshot(false, None, "pressure.csv")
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
            result: snapshot(false, None, "drive-preview.csv"),
        };

        assert!(state.begin(&view));
        assert!(!state.begin(&view), "正在处理时不要重复启停");
        state.apply(&view, &visible, &old);
        assert!(view.get_system_pressure_path().is_empty(), "旧观察不能在操作期间显示预计路径");
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "最近一次查询成功",
            "旧观察不能覆盖命令状态"
        );

        view.set_active_page(PageKey::Organizer);
        state.finish(&view, &snapshot(true, None, "temp-actual.csv"));
        assert!(!view.pending());
        assert!(view.get_system_pressure_running(), "切页也应接收命令终态");
        assert_eq!(view.get_system_pressure_path().as_str(), "temp-actual.csv");
        view.set_active_page(PageKey::SystemPressure);
        state.apply(&view, &visible, &old);
        assert_eq!(view.get_system_pressure_path().as_str(), "temp-actual.csv", "旧观察不能覆盖后台路径");
        assert!(
            view.get_system_pressure_running(),
            "操作前采样不能覆盖操作后状态"
        );

        old.revision = state.revision.load(Ordering::Relaxed);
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

        view.set_path("drive-preview.csv");
        assert!(state.begin(&view));
        state.finish(&view, &Err("退出通信失败".into()));
        assert!(!view.pending());
        assert!(!view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "未运行 · 记录已停止".into(),
                "退出通信失败".into()
            ),
            "命令失败只保留错误文案，实际状态不被改写"
        );

        let observe = |result| {
            state.apply(
                &view,
                &visible,
                &Sample {
                    revision: state.revision.load(Ordering::Relaxed),
                    result,
                },
            )
        };
        observe(snapshot(true, None, "pressure.csv"));
        assert!(view.get_system_pressure_running(), "实际已启动时按钮可停止");
        assert_eq!(view.get_system_pressure_path().as_str(), "pressure.csv");
        assert_eq!(
            feedback(&view),
            (
                "正在记录 · 独立后台运行中".into(),
                "退出通信失败".into()
            ),
            "后续观察更新实际状态但保留命令错误"
        );
        observe(snapshot(false, Some("pressure.csv 被占用"), "pressure.csv"));
        assert!(!view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "记录已停止 · 请查看错误".into(),
                "退出通信失败\n当前状态：pressure.csv 被占用".into()
            )
        );

        assert!(state.begin(&view));
        assert!(view.pending());
        assert_eq!(
            view.get_system_pressure_error().as_str(),
            "",
            "下一次操作清除上次命令错误"
        );
        state.finish(&view, &snapshot(false, None, "pressure.csv"));
        assert_eq!(
            feedback(&view),
            ("未运行 · 记录已停止".into(), String::new())
        );
        observe(snapshot(true, Some("pressure.csv 写入失败"), "pressure.csv"));
        assert!(view.get_system_pressure_running());
        assert_eq!(
            feedback(&view),
            (
                "记录异常 · 独立后台仍在运行".into(),
                "pressure.csv 写入失败".into()
            ),
            "命令成功后观察到的实际错误正常显示"
        );
        observe(snapshot(false, None, "pressure.csv"));
        assert_eq!(
            feedback(&view),
            ("未运行 · 记录已停止".into(), String::new())
        );
    }

    #[test]
    fn commands_finish_off_page_and_replace_preview_with_recorded_output_path() {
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
        view.set_path("drive-preview.csv");
        view.invoke_system_pressure_start();
        view.invoke_system_pressure_stop();
        view.set_active_page(PageKey::Organizer);
        assert!(runtime.run_one());
        assert!(!runtime.run_one(), "挂起的启动请求不能被重复操作打断");
        assert!(view.pending() && !view.get_system_pressure_running());
        assert!(runtime.display_one(&view));
        assert!(!view.pending());
        assert!(view.get_system_pressure_running());
        assert_eq!(view.get_system_pressure_path().as_str(), "pressure.csv");
        assert_eq!(
            view.get_system_pressure_error().as_str(),
            "pressure.csv 被占用"
        );

        view.set_active_page(PageKey::SystemPressure);
        view.invoke_system_pressure_stop();
        view.set_active_page(PageKey::Organizer);
        assert!(runtime.run_one());
        assert!(runtime.display_one(&view));
        assert!(!view.pending() && !view.get_system_pressure_running());
        assert_eq!(view.get_system_pressure_path().as_str(), "pressure.csv");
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
        assert!(view.get_system_pressure_path().is_empty());
        assert_eq!(
            view.get_system_pressure_status().as_str(),
            "正在查询实际运行状态…"
        );
        assert!(runtime.run_one());
        assert!(runtime.display_one(&view));
        assert!(view.get_system_pressure_running());
        assert_eq!(view.get_system_pressure_path().as_str(), "current.csv");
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
                result: snapshot(true, None, "pressure.csv"),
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
    fn observer_displays_the_backend_path_when_recording_starts_and_stops_on_page_close() {
        let view = model();
        view.set_active_page(PageKey::SystemPressure);
        let state = ActionState::default();
        let mut active = Some(Arc::new(()));
        let visible = Arc::downgrade(active.as_ref().unwrap());
        let mut results = [
            snapshot(false, None, "drive-preview.csv"),
            snapshot(true, None, "temp-actual.csv"),
        ]
        .into_iter();
        observe(
            &visible,
            &state,
            || results.next().expect("离开页面后不可再采样"),
            || {
                if view.get_system_pressure_running() {
                    active.take();
                } else {
                    assert_eq!(view.get_system_pressure_path().as_str(), "drive-preview.csv");
                }
                true
            },
            |sample| {
                state.apply(&view, &visible, &sample);
                true
            },
        );
        assert_eq!(view.get_system_pressure_path().as_str(), "temp-actual.csv");
        assert!(view.get_system_pressure_running());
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
