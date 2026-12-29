//! 页面只观察托盘后台的状态；关闭 GUI 不改变监听状态。
use super::{
    welink_forwarding::{page_changed, PageContext, PageDelivery, PageRuntime, Refresh, SlintPage},
    AppWindow, Cell, ComponentHandle, Duration, Rc,
};
use jchtools_red_zone_clipboard::{request, Action, ContentKind, Outcome, Phase, Status};
use jchtools_ui::{PageKey, RedClipboardRecord, RedClipboardView};
use slint::{Model, ModelRc, VecModel};
use std::sync::Arc;


trait Runtime: PageRuntime<AppWindow> {
    fn visible(&self, ui: &AppWindow) -> bool;
    fn exit_blocked(&self) -> bool;
}

impl Runtime for SlintPage {
    fn visible(&self, ui: &AppWindow) -> bool {
        ui.visible() && !ui.minimized()
    }

    fn exit_blocked(&self) -> bool {
        super::exit_paused() || super::exit_stopping()
    }
}

fn observing(ui: &AppWindow, runtime: &impl Runtime) -> bool {
    ui.get_active_page() == PageKey::RedZoneClipboard
        && runtime.visible(ui)
        && !runtime.exit_blocked()
}

fn status_view(
    result: Result<Status, String>,
) -> (RedClipboardView, Option<Vec<RedClipboardRecord>>) {
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            // 保留已知记录；读取失败不代表监听已停止或历史已清空。
            return (
                RedClipboardView {
                    status: "无法确认后台状态".into(),
                    error: error.into(),
                    read_failed: true,
                    ..RedClipboardView::default()
                },
                None,
            );
        }
    };
    let (label, active, stoppable) = match status.phase {
        Phase::Stopped => ("未启动", false, false),
        Phase::Starting => ("正在启动…", false, true),
        Phase::Listening => ("正在监听", true, true),
        Phase::Waiting => ("等待上传", true, true),
        Phase::Uploading => ("正在上传", true, true),
        Phase::Stopping => ("正在停止…", false, false),
        Phase::Suspended => ("已暂停上传", false, true),
    };
    let view = RedClipboardView {
        status: label.into(),
        error: status.error.unwrap_or_default().into(),
        active,
        startable: matches!(status.phase, Phase::Stopped),
        stoppable,
        read_failed: false,
        awaiting_start: false,
    };
    let rows = status
        .records
        .into_iter()
        .take(10)
        .map(|record| RedClipboardRecord {
            time: record.time.into(),
            kind: match record.kind {
                ContentKind::Text => "文字",
                ContentKind::Image => "图片",
            }
            .into(),
            size: format!("{} B", record.bytes).into(),
            outcome: match record.outcome {
                Outcome::Uploading => "上传中",
                Outcome::Success => "上传成功",
                Outcome::Failed => "上传失败",
                Outcome::Unconfirmed => "结果未确认",
            }
            .into(),
            reason: record.reason.unwrap_or_default().into(),
        })
        .collect();
    (view, Some(rows))
}

fn apply_status(ui: &AppWindow, result: Result<Status, String>, command: Option<Action>) {
    let (mut view, rows) = status_view(result);
    if !ui.get_red_clipboard_command_error().is_empty() {
        let start = command.map_or_else(
            || ui.get_red_clipboard_view().awaiting_start,
            |action| matches!(action, Action::Start),
        );
        if (start && view.active) || (!start && view.startable) {
            ui.set_red_clipboard_command_error("".into());
        } else {
            view.awaiting_start = start;
        }
    }
    ui.set_red_clipboard_view(view);
    if let Some(rows) = rows {
        if ui
            .get_red_clipboard_records()
            .iter()
            .ne(rows.iter().cloned())
        {
            ui.set_red_clipboard_records(Rc::new(VecModel::from(rows)).into());
        }
    }
}

fn refresh(
    ui: &AppWindow,
    state: &Arc<Refresh>,
    runtime: &impl Runtime,
    request: impl Fn(Action) -> Result<Status, String> + Send + 'static,
) {
    if !observing(ui, runtime) {
        return;
    }
    let Some(revision) = state.begin(!ui.get_red_clipboard_operation().is_empty()) else {
        return;
    };
    let delivery = runtime.delivery(ui);
    let state = Arc::clone(state);
    let observer = runtime.clone();
    runtime.worker(move || {
        let result = state.current(revision).then(|| request(Action::Status));
        delivery.post(move |ui| {
            if let Some(result) = state.finish(revision, || observing(ui, &observer), result) {
                apply_status(ui, result, None);
            }
        });
    });
}

struct Command {
    action: Action,
    pending: &'static str,
    failed: &'static str,
}

impl Command {
    fn available(
        start: bool,
        view: &RedClipboardView,
        confirmation_open: bool,
        busy: bool,
    ) -> Option<Self> {
        if confirmation_open || busy {
            return None;
        }
        if start && view.startable {
            Some(Self {
                action: Action::Start,
                pending: "正在请求启动…",
                failed: "启动请求未确认",
            })
        } else if !start && view.stoppable {
            Some(Self {
                action: Action::Stop,
                pending: "正在请求停止…",
                failed: "停止请求未确认",
            })
        } else {
            None
        }
    }

    fn feedback(&self, result: Result<Status, String>) -> (Result<Status, String>, Option<String>) {
        match result {
            Ok(status) => (Ok(status), None),
            Err(error) => (
                Err(String::new()),
                Some(format!("{}：{error}", self.failed)),
            ),
        }
    }
}

fn send_command(
    ui: &AppWindow,
    state: &Arc<Refresh>,
    start: bool,
    runtime: &impl Runtime,
    request: impl Fn(Action) -> Result<Status, String> + Send + 'static,
) {
    if !observing(ui, runtime) {
        return;
    }
    let Some(command) = Command::available(
        start,
        &ui.get_red_clipboard_view(),
        ui.get_confirm_kind() != 0,
        !ui.get_red_clipboard_operation().is_empty(),
    ) else {
        return;
    };
    state.invalidate();
    ui.set_red_clipboard_operation(command.pending.into());
    ui.set_red_clipboard_command_error("".into());
    let delivery = runtime.delivery(ui);
    let state = Arc::clone(state);
    let follow_up = runtime.clone();
    runtime.worker(move || {
        let result = request(command.action);
        delivery.post(move |ui| {
            ui.set_red_clipboard_operation("".into());
            if observing(ui, &follow_up) {
                let (status, error) = command.feedback(result);
                if let Some(error) = error {
                    ui.set_red_clipboard_command_error(error.into());
                }
                apply_status(ui, status, Some(command.action));
                refresh(ui, &state, &follow_up, request);
            }
        });
    });
}

fn observe_page(
    ui: &AppWindow,
    state: &Arc<Refresh>,
    current: &Cell<Option<()>>,
    runtime: &impl Runtime,
    request: impl Fn(Action) -> Result<Status, String> + Send + 'static,
    stop_polling: impl FnOnce(),
    start_polling: impl FnOnce(),
) {
    page_changed(
        state,
        current,
        (ui.get_active_page() == PageKey::RedZoneClipboard).then_some(()),
        stop_polling,
        || {
            ui.set_red_clipboard_view(RedClipboardView::default());
            ui.set_red_clipboard_records(ModelRc::default());
            ui.set_red_clipboard_command_error("".into());
            refresh(ui, state, runtime, request);
            start_polling();
        },
    );
}

pub(super) fn wire(ui: &AppWindow) -> Rc<slint::Timer> {
    wire_with_runtime(ui, Arc::new(Refresh::default()), SlintPage, request)
}

fn wire_with_runtime(
    ui: &AppWindow,
    state: Arc<Refresh>,
    runtime: impl Runtime,
    request: impl Fn(Action) -> Result<Status, String> + Clone + Send + 'static,
) -> Rc<slint::Timer> {
    let dispatch = {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        let runtime = runtime.clone();
        let request = request.clone();
        move |start| {
            if let Some(ui) = weak.upgrade() {
                send_command(&ui, &state, start, &runtime, request.clone());
            }
        }
    };
    let start = dispatch.clone();
    ui.on_red_clipboard_start(move || start(true));
    ui.on_red_clipboard_stop(move || dispatch(false));

    let timer = Rc::new(slint::Timer::default());
    let page_changed = {
        let current = Cell::new(None);
        let weak = ui.as_weak();
        let timer = Rc::downgrade(&timer);
        move || {
            let (Some(ui), Some(timer)) = (weak.upgrade(), timer.upgrade()) else {
                return;
            };
            observe_page(
                &ui,
                &state,
                &current,
                &runtime,
                request.clone(),
                || timer.stop(),
                || {
                    let (weak, state) = (weak.clone(), Arc::clone(&state));
                    let runtime = runtime.clone();
                    let request = request.clone();
                    timer.start(
                        slint::TimerMode::Repeated,
                        Duration::from_secs(1),
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                refresh(&ui, &state, &runtime, request.clone());
                            }
                        },
                    );
                },
            );
        }
    };
    page_changed();
    ui.on_red_clipboard_visibility_changed(page_changed);
    timer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::{model_fixture::model, welink_forwarding::page_test::MemoryRuntime};
    use jchtools_red_zone_clipboard::Record;
    use std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
    };

    struct Environment {
        visible: AtomicBool,
        exiting: AtomicBool,
    }

    #[derive(Clone)]
    struct TestRuntime {
        queue: MemoryRuntime<AppWindow>,
        environment: Arc<Environment>,
    }

    impl PageRuntime<AppWindow> for TestRuntime {
        type Delivery = MemoryRuntime<AppWindow>;

        fn worker(&self, job: impl FnOnce() + Send + 'static) {
            self.queue.worker(job);
        }

        fn delivery(&self, _: &AppWindow) -> Self::Delivery {
            self.queue.clone()
        }
    }

    impl Runtime for TestRuntime {
        fn visible(&self, _: &AppWindow) -> bool {
            self.environment.visible.load(Ordering::Relaxed)
        }

        fn exit_blocked(&self) -> bool {
            self.environment.exiting.load(Ordering::Relaxed)
        }
    }

    fn controller(
        request: impl Fn(Action) -> Result<Status, String> + Clone + Send + 'static,
    ) -> (AppWindow, TestRuntime, Arc<Refresh>, Rc<slint::Timer>) {
        let ui = model();
        let runtime = TestRuntime {
            queue: MemoryRuntime::default(),
            environment: Arc::new(Environment {
                visible: AtomicBool::new(true),
                exiting: AtomicBool::new(false),
            }),
        };
        let state = Arc::new(Refresh::default());
        let timer = wire_with_runtime(&ui, state.clone(), runtime.clone(), request);
        ui.set_active_page(PageKey::RedZoneClipboard);
        ui.invoke_red_clipboard_visibility_changed();
        (ui, runtime, state, timer)
    }

    fn present(runtime: &TestRuntime, ui: &AppWindow) {
        assert!(runtime.queue.run_one());
        assert!(runtime.queue.display_one(ui));
    }

    fn response(
        calls: impl IntoIterator<Item = (Action, Result<Status, String>)>,
    ) -> impl Fn(Action) -> Result<Status, String> + Send + Clone + 'static {
        let calls: Arc<Mutex<VecDeque<_>>> = Arc::new(Mutex::new(calls.into_iter().collect()));
        move |action| {
            let (expected, result) = calls.lock().unwrap().pop_front().expect("意外访问后台");
            assert_eq!(
                std::mem::discriminant(&action),
                std::mem::discriminant(&expected)
            );
            result
        }
    }

    fn listening() -> Status {
        Status {
            phase: Phase::Listening,
            records: vec![Record {
                time: "12:00:00".into(),
                kind: ContentKind::Text,
                bytes: 13,
                outcome: Outcome::Success,
                reason: None,
            }],
            ..Status::default()
        }
    }

    #[test]
    fn page_queries_preserve_history_on_read_failure_but_not_on_reentry() {
        let request = response([
            (Action::Status, Ok(listening())),
            (Action::Status, Ok(listening())),
            (Action::Status, Err("无法联系后台".into())),
            (Action::Status, Ok(Status::default())),
        ]);
        let (ui, runtime, state, _timer) = controller(request.clone());
        ui.invoke_red_clipboard_visibility_changed();
        present(&runtime, &ui);
        assert_eq!(
            ui.get_red_clipboard_records()
                .row_data(0)
                .unwrap()
                .size
                .as_str(),
            "13 B"
        );
        assert!(ui.get_red_clipboard_view().active);

        refresh(&ui, &state, &runtime, request.clone());
        present(&runtime, &ui);
        assert_eq!(ui.get_red_clipboard_records().row_count(), 1);
        refresh(&ui, &state, &runtime, request);
        present(&runtime, &ui);
        let view = ui.get_red_clipboard_view();
        assert!(view.read_failed && !view.stoppable);
        assert_eq!(
            ui.get_red_clipboard_records()
                .row_data(0)
                .unwrap()
                .outcome
                .as_str(),
            "上传成功"
        );

        ui.invoke_red_clipboard_visibility_changed();
        assert!(ui.get_red_clipboard_view().read_failed);
        assert_eq!(ui.get_red_clipboard_records().row_count(), 1);
        ui.set_active_page(PageKey::Organizer);
        ui.invoke_red_clipboard_visibility_changed();
        assert_eq!(ui.get_red_clipboard_records().row_count(), 1);
        ui.set_active_page(PageKey::RedZoneClipboard);
        ui.invoke_red_clipboard_visibility_changed();
        assert_eq!(ui.get_red_clipboard_records().row_count(), 0);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_view().startable);
    }

    #[test]
    fn command_invalidates_poll_and_failed_stop_waits_for_actual_state() {
        let request = response([
            (Action::Status, Ok(listening())),
            (Action::Stop, Err("等待超时".into())),
            (Action::Status, Ok(listening())),
            (Action::Status, Ok(Status::default())),
        ]);
        let (ui, runtime, state, _timer) = controller(request.clone());
        present(&runtime, &ui);
        ui.set_confirm_kind(1);
        ui.invoke_red_clipboard_stop();
        ui.set_confirm_kind(0);
        runtime.environment.exiting.store(true, Ordering::Relaxed);
        ui.invoke_red_clipboard_stop();
        runtime.environment.exiting.store(false, Ordering::Relaxed);
        runtime.environment.visible.store(false, Ordering::Relaxed);
        ui.invoke_red_clipboard_stop();
        refresh(&ui, &state, &runtime, request.clone());
        assert!(!runtime.queue.run_one());
        assert!(ui.get_red_clipboard_operation().is_empty());
        assert!(ui.get_red_clipboard_view().active);
        runtime.environment.visible.store(true, Ordering::Relaxed);

        refresh(&ui, &state, &runtime, request.clone());
        ui.invoke_red_clipboard_stop();
        refresh(&ui, &state, &runtime, request.clone());
        assert!(!ui.get_red_clipboard_operation().is_empty());
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_view().active);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_operation().is_empty());
        assert!(ui.get_red_clipboard_view().read_failed);
        assert_eq!(
            ui.get_red_clipboard_command_error().as_str(),
            "停止请求未确认：等待超时"
        );
        assert_eq!(ui.get_red_clipboard_records().row_count(), 1);
        present(&runtime, &ui);
        let view = ui.get_red_clipboard_view();
        assert!(view.active && !view.read_failed);
        assert!(!ui.get_red_clipboard_command_error().is_empty());
        refresh(&ui, &state, &runtime, request);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_view().startable);
        assert!(ui.get_red_clipboard_command_error().is_empty());
    }

    #[test]
    fn failed_start_warning_survives_read_failure_until_listening() {
        let request = response([
            (Action::Status, Ok(Status::default())),
            (Action::Start, Err("等待超时".into())),
            (Action::Status, Err("读取失败".into())),
            (Action::Status, Ok(Status::default())),
            (Action::Status, Ok(listening())),
        ]);
        let (ui, runtime, state, _timer) = controller(request.clone());
        present(&runtime, &ui);
        ui.invoke_red_clipboard_start();
        present(&runtime, &ui);
        present(&runtime, &ui);
        assert!(!ui.get_red_clipboard_command_error().is_empty());
        refresh(&ui, &state, &runtime, request.clone());
        present(&runtime, &ui);
        assert!(!ui.get_red_clipboard_command_error().is_empty());
        refresh(&ui, &state, &runtime, request);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_view().active);
        assert!(ui.get_red_clipboard_command_error().is_empty());
    }

    #[test]
    fn hidden_page_ignores_completed_command_and_rechecks_on_next_observation() {
        let request = response([
            (Action::Status, Ok(Status::default())),
            (Action::Start, Ok(listening())),
            (Action::Status, Ok(listening())),
            (
                Action::Stop,
                Ok(Status {
                    phase: Phase::Stopping,
                    ..Status::default()
                }),
            ),
            (Action::Status, Ok(Status::default())),
        ]);
        let (ui, runtime, state, _timer) = controller(request.clone());
        present(&runtime, &ui);
        ui.invoke_red_clipboard_start();
        runtime.environment.visible.store(false, Ordering::Relaxed);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_operation().is_empty());
        assert!(!ui.get_red_clipboard_view().active);
        assert!(!runtime.queue.run_one());

        runtime.environment.visible.store(true, Ordering::Relaxed);
        refresh(&ui, &state, &runtime, request);
        present(&runtime, &ui);
        assert!(ui.get_red_clipboard_view().active);
        ui.invoke_red_clipboard_stop();
        assert!(!ui.get_red_clipboard_operation().is_empty());
        assert!(ui.get_red_clipboard_view().active);
        present(&runtime, &ui);
        let view = ui.get_red_clipboard_view();
        assert_eq!(view.status.as_str(), "正在停止…");
        assert!(!view.startable && ui.get_red_clipboard_operation().is_empty());
        present(&runtime, &ui);
        let view = ui.get_red_clipboard_view();
        assert!(view.startable && !view.active);
    }

    #[test]
    fn status_controls_allow_only_actions_meaningful_for_the_current_phase() {
        for (phase, label, active, startable, stoppable) in [
            (Phase::Stopped, "未启动", false, true, false),
            (Phase::Starting, "正在启动…", false, false, true),
            (Phase::Listening, "正在监听", true, false, true),
            (Phase::Waiting, "等待上传", true, false, true),
            (Phase::Uploading, "正在上传", true, false, true),
            (Phase::Stopping, "正在停止…", false, false, false),
            (Phase::Suspended, "已暂停上传", false, false, true),
        ] {
            let (view, _) = status_view(Ok(Status {
                phase,
                ..Status::default()
            }));
            assert_eq!(view.status.as_str(), label);
            assert_eq!(view.active, active);
            assert_eq!(
                Command::available(true, &view, false, false).is_some(),
                startable
            );
            assert_eq!(
                Command::available(false, &view, false, false).is_some(),
                stoppable
            );
        }
    }

    #[test]
    fn upload_history_is_bounded_and_read_failure_does_not_erase_it() {
        let outcomes = [
            Outcome::Uploading,
            Outcome::Success,
            Outcome::Failed,
            Outcome::Unconfirmed,
        ];
        let (view, rows) = status_view(Ok(Status {
            phase: Phase::Suspended,
            error: Some("上传故障".into()),
            records: (0..12)
                .map(|i| Record {
                    time: format!("12:00:{i:02}"),
                    kind: if i % 2 == 0 {
                        ContentKind::Text
                    } else {
                        ContentKind::Image
                    },
                    bytes: 100 + i as u64,
                    outcome: outcomes[i % 4],
                    reason: (i == 2).then(|| "请求超时".into()),
                })
                .collect(),
        }));
        assert_eq!(view.error.as_str(), "上传故障");
        let rows = rows.unwrap();
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[9].time.as_str(), "12:00:09");
        assert_eq!(rows[0].kind.as_str(), "文字");
        assert_eq!(rows[1].kind.as_str(), "图片");
        assert_eq!(rows[2].size.as_str(), "102 B");
        assert_eq!(rows[2].reason.as_str(), "请求超时");
        assert_eq!(
            rows[..4]
                .iter()
                .map(|row| row.outcome.as_str())
                .collect::<Vec<_>>(),
            ["上传中", "上传成功", "上传失败", "结果未确认"]
        );

        let (unknown, update) = status_view(Err("无法联系后台".into()));
        assert!(unknown.read_failed && !unknown.startable && !unknown.stoppable);
        assert_eq!(unknown.status.as_str(), "无法确认后台状态");
        assert_eq!(unknown.error.as_str(), "无法联系后台");
        assert!(update.is_none());
        assert!(status_view(Ok(Status::default())).1.unwrap().is_empty());
    }

    #[test]
    fn command_errors_cannot_claim_service_is_stopped_or_clear_history() {
        let stopped = status_view(Ok(Status::default())).0;
        assert!(Command::available(true, &stopped, true, false).is_none());
        assert!(Command::available(true, &stopped, false, true).is_none());
        let start = Command::available(true, &stopped, false, false).unwrap();
        assert!(matches!(start.action, Action::Start));
        assert_eq!(start.pending, "正在请求启动…");
        let (status, error) = start.feedback(Ok(Status {
            phase: Phase::Starting,
            ..Status::default()
        }));
        assert!(error.is_none());
        let (view, _) = status_view(status);
        let stop = Command::available(false, &view, false, false).unwrap();
        assert!(matches!(stop.action, Action::Stop));
        assert_eq!(stop.pending, "正在请求停止…");
        for (command, message) in [
            (start, "启动请求未确认：超时"),
            (stop, "停止请求未确认：超时"),
        ] {
            let (status, error) = command.feedback(Err("超时".into()));
            let (view, rows) = status_view(status);
            assert!(view.read_failed && !view.startable && !view.stoppable);
            assert!(rows.is_none());
            assert_eq!(error.as_deref(), Some(message));
        }
    }
}
