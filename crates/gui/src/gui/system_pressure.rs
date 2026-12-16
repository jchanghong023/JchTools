//! 系统压力记录：仅在页面可见时观察，手动操作独立于观察生命周期。
use super::{mpsc, AppWindow, ComponentHandle, Duration, Rc, RefCell};
use jchtools_system_pressure::{self as pressure, Snapshot};
use std::{
    path::Path,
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

fn observe(
    ui: &slint::Weak<AppWindow>,
    visible: &Weak<()>,
    stop: &mpsc::Receiver<()>,
    state: &Arc<ActionState>,
) {
    if visible.strong_count() == 0 {
        return;
    }
    let mut path = Some(pressure::output_path());
    while visible.strong_count() != 0 {
        let revision = state.revision.load(Ordering::Relaxed);
        let result = pressure::status();
        let (visible, state, path) = (visible.clone(), state.clone(), path.take());
        if ui
            .upgrade_in_event_loop(move |ui| {
                apply_observation(&ui, &visible, &state, revision, path.as_deref(), &result);
            })
            .is_err()
        {
            return;
        }
        // 释放发送端会立即唤醒观察线程，不影响独立采集进程。
        if stop.recv_timeout(Duration::from_secs(1)) != Err(mpsc::RecvTimeoutError::Timeout) {
            return;
        }
    }
}

fn apply_observation(
    ui: &AppWindow,
    visible: &Weak<()>,
    state: &ActionState,
    revision: u64,
    path: Option<&Path>,
    result: &Result<Snapshot, String>,
) {
    if ui.get_screen() != SCREEN || visible.strong_count() == 0 {
        return;
    }
    if let Some(path) = path {
        ui.set_system_pressure_path(path.display().to_string().into());
    }
    if !ui.get_system_pressure_pending() && state.revision.load(Ordering::Relaxed) == revision {
        let error = state.error.lock().unwrap_or_else(PoisonError::into_inner);
        apply_status(ui, result, error.as_deref());
    }
}

fn apply_status(ui: &AppWindow, result: &Result<Snapshot, String>, action_error: Option<&str>) {
    let path = ui.get_system_pressure_path();
    match result {
        Ok(snapshot) => {
            ui.set_system_pressure_running(snapshot.running);
            ui.set_system_pressure_status(
                match (snapshot.running, snapshot.error.is_some()) {
                    (true, false) => "正在记录 · 独立后台运行中",
                    (true, true) => "记录异常 · 独立后台仍在运行",
                    (false, false) => "未运行 · 记录已停止",
                    (false, true) => "记录已停止 · 请查看错误",
                }
                .into(),
            );
            let error = snapshot.error.as_deref().or(action_error);
            ui.set_system_pressure_error(
                error
                    .map_or_else(String::new, |error| format!("{path}：{error}"))
                    .into(),
            );
        }
        Err(error) => {
            ui.set_system_pressure_status("无法确认实际运行状态".into());
            ui.set_system_pressure_error(format!("{path}：{error}").into());
        }
    }
}

fn send_action(ui: &AppWindow, state: Arc<ActionState>, command: Command) {
    if ui.get_system_pressure_pending() {
        return;
    }
    ui.set_system_pressure_error("".into());
    ui.set_system_pressure_pending(true);
    state.revision.fetch_add(1, Ordering::Relaxed);
    let needs_path = ui.get_system_pressure_path().is_empty();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let path = needs_path.then(pressure::output_path);
        let result = match command {
            Command::Start => pressure::start(),
            Command::Stop => pressure::stop(),
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            // 命令终态不以页面可见为条件；拒绝操作期间取到的旧状态。
            state.revision.fetch_add(1, Ordering::Relaxed);
            ui.set_system_pressure_pending(false);
            if let Some(path) = path {
                if ui.get_system_pressure_path().is_empty() {
                    ui.set_system_pressure_path(path.display().to_string().into());
                }
            }
            let mut error = state.error.lock().unwrap_or_else(PoisonError::into_inner);
            *error = result.as_ref().err().cloned();
            apply_status(&ui, &result, error.as_deref());
        });
    });
}

pub(super) fn wire_system_pressure(ui: &AppWindow) -> Rc<PressureObserver> {
    let observer = Rc::new(PressureObserver::default());
    {
        let weak = ui.as_weak();
        let state = observer.state.clone();
        ui.on_system_pressure_start(move || {
            if let Some(ui) = weak.upgrade() {
                send_action(&ui, state.clone(), Command::Start);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = observer.state.clone();
        ui.on_system_pressure_stop(move || {
            if let Some(ui) = weak.upgrade() {
                send_action(&ui, state.clone(), Command::Stop);
            }
        });
    }
    let visibility = {
        let weak = ui.as_weak();
        let observer = Rc::downgrade(&observer);
        move |visible: bool| {
            let (Some(ui), Some(observer)) = (weak.upgrade(), observer.upgrade()) else {
                return;
            };
            if visible != (ui.get_screen() == SCREEN) {
                return;
            }
            let mut observation = observer.observation.borrow_mut();
            if !visible {
                *observation = None;
            } else if observation.is_none() {
                ui.set_system_pressure_status("正在查询实际运行状态…".into());
                let (stop, receiver) = mpsc::channel();
                let visible = Arc::new(());
                let worker_visible = Arc::downgrade(&visible);
                *observation = Some(Observation {
                    _visible: visible,
                    _stop: stop,
                });
                let (ui, state) = (ui.as_weak(), observer.state.clone());
                std::thread::spawn(move || observe(&ui, &worker_visible, &receiver, &state));
            }
        }
    };
    visibility(ui.get_screen() == SCREEN);
    ui.on_pressure_visible_changed(visibility);
    observer
}

#[cfg(test)]
#[test]
fn pressure_reentry_rejects_results_from_hidden_or_previous_observation() {
    super::gui_tests::with_gui(|app| {
        let ui = &app.ui;
        let state = ActionState::default();
        let old_owner = Arc::new(());
        let old = Arc::downgrade(&old_owner);
        let running = Ok(Snapshot {
            running: true,
            error: None,
        });
        let stopped = Ok(Snapshot {
            running: false,
            error: None,
        });

        ui.set_screen(0);
        apply_observation(ui, &old, &state, 0, Some(Path::new("old.csv")), &running);
        assert!(ui.get_system_pressure_path().is_empty());
        assert!(!ui.get_system_pressure_running());
        drop(old_owner);

        ui.set_screen(SCREEN);
        let current_owner = Arc::new(());
        let current = Arc::downgrade(&current_owner);
        apply_observation(ui, &old, &state, 0, Some(Path::new("old.csv")), &stopped);
        assert!(ui.get_system_pressure_path().is_empty());
        apply_observation(
            ui,
            &current,
            &state,
            0,
            Some(Path::new("current.csv")),
            &running,
        );
        assert_eq!(ui.get_system_pressure_path().as_str(), "current.csv");
        assert!(
            ui.get_system_pressure_running(),
            "重入后须反映已经在运行的独立采集"
        );
        state.revision.store(1, Ordering::Relaxed);
        apply_observation(ui, &current, &state, 0, None, &stopped);
        assert!(
            ui.get_system_pressure_running(),
            "旧观察不得覆盖新操作的真实状态"
        );
    })
    .unwrap_or_else(|error| panic!("{error}"));
}
