//! 页面只观察托盘后台的状态；关闭 GUI 不改变监听状态。
use super::{AppWindow, Cell, ComponentHandle, Duration, Rc};
use jchtools_red_zone_clipboard::{request, Action, ContentKind, Outcome, Phase, Status};
use jchtools_ui::{RedClipboardRecord, RedClipboardView};
use slint::{Model, VecModel};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

pub(super) const SCREEN: i32 = 14;

#[derive(Default)]
struct Refresh {
    revision: AtomicU64,
    in_flight: AtomicBool,
}

impl Refresh {
    fn invalidate(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
}

fn observing(ui: &AppWindow) -> bool {
    ui.get_screen() == SCREEN
        && ui.window().is_visible()
        && !ui.window().is_minimized()
        && !ui.get_update_handoff()
        && !super::exit_paused()
        && !super::exit_stopping()
}

fn apply_status(ui: &AppWindow, result: Result<Status, String>) {
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            // 保留已知记录；读取失败不代表监听已停止或历史已清空。
            ui.set_red_clipboard_view(RedClipboardView {
                status: "无法确认后台状态".into(),
                error: error.into(),
                read_failed: true,
                ..RedClipboardView::default()
            });
            return;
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
    ui.set_red_clipboard_view(RedClipboardView {
        status: label.into(),
        error: status.error.unwrap_or_default().into(),
        active,
        startable: matches!(status.phase, Phase::Stopped),
        stoppable,
        read_failed: false,
    });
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
        .collect::<Vec<_>>();
    if ui
        .get_red_clipboard_records()
        .iter()
        .ne(rows.iter().cloned())
    {
        ui.set_red_clipboard_records(Rc::new(VecModel::from(rows)).into());
    }
}

fn refresh(ui: &AppWindow, state: &Arc<Refresh>) {
    if !observing(ui)
        || !ui.get_red_clipboard_operation().is_empty()
        || state.in_flight.swap(true, Ordering::Relaxed)
    {
        return;
    }
    let weak = ui.as_weak();
    let state = Arc::clone(state);
    let revision = state.revision.load(Ordering::Relaxed);
    std::thread::spawn(move || {
        let result =
            (state.revision.load(Ordering::Relaxed) == revision).then(|| request(Action::Status));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            state.in_flight.store(false, Ordering::Relaxed);
            if let Some(result) = result
                .filter(|_| state.revision.load(Ordering::Relaxed) == revision && observing(&ui))
            {
                apply_status(&ui, result);
            }
        });
    });
}

fn command_allowed(ui: &AppWindow, start: bool) -> bool {
    if ui.get_confirm_kind() != 0 || !ui.get_red_clipboard_operation().is_empty() {
        return false;
    }
    let view = ui.get_red_clipboard_view();
    if start {
        view.startable
    } else {
        view.stoppable
    }
}

fn send_command(ui: &AppWindow, state: &Arc<Refresh>, start: bool) {
    if !observing(ui) || !command_allowed(ui, start) {
        return;
    }
    state.invalidate();
    let (action, pending, failed) = if start {
        (Action::Start, "正在请求启动…", "启动请求未确认")
    } else {
        (Action::Stop, "正在请求停止…", "停止请求未确认")
    };
    ui.set_red_clipboard_operation(pending.into());
    ui.set_red_clipboard_command_error("".into());
    let weak = ui.as_weak();
    let state = Arc::clone(state);
    std::thread::spawn(move || {
        let result = request(action);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_red_clipboard_operation("".into());
            if observing(&ui) {
                match result {
                    Ok(status) => apply_status(&ui, Ok(status)),
                    Err(error) => {
                        ui.set_red_clipboard_command_error(format!("{failed}：{error}").into());
                        apply_status(&ui, Err(String::new()));
                    }
                }
                refresh(&ui, &state);
            }
        });
    });
}

pub(super) fn wire(ui: &AppWindow) -> Rc<slint::Timer> {
    let state = Arc::new(Refresh::default());
    let dispatch = {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        move |start| {
            if let Some(ui) = weak.upgrade() {
                send_command(&ui, &state, start);
            }
        }
    };
    let start = dispatch.clone();
    ui.on_red_clipboard_start(move || start(true));
    ui.on_red_clipboard_stop(move || dispatch(false));

    let timer = Rc::new(slint::Timer::default());
    let page_changed = {
        let current = Cell::new(false);
        let weak = ui.as_weak();
        let timer = Rc::downgrade(&timer);
        move || {
            let (Some(ui), Some(timer)) = (weak.upgrade(), timer.upgrade()) else {
                return;
            };
            let on_page = ui.get_screen() == SCREEN;
            if current.replace(on_page) == on_page {
                return;
            }
            state.invalidate();
            timer.stop();
            if on_page {
                ui.set_red_clipboard_view(RedClipboardView::default());
                ui.set_red_clipboard_records(Default::default());
                ui.set_red_clipboard_command_error("".into());
                refresh(&ui, &state);
                let (weak, state) = (weak.clone(), Arc::clone(&state));
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_secs(1),
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            refresh(&ui, &state);
                        }
                    },
                );
            }
        }
    };
    page_changed();
    ui.on_red_clipboard_visibility_changed(page_changed);
    timer
}

#[cfg(test)]
#[test]
fn red_clipboard_controls_and_history_follow_confirmed_backend_state() {
    use jchtools_red_zone_clipboard::Record;

    super::gui_tests::with_gui(|app| {
        let ui = &app.ui;
        ui.invoke_select_tool("red-zone-clipboard".into());
        assert_eq!(ui.get_screen(), SCREEN);
        assert!(!command_allowed(ui, true));
        apply_status(ui, Ok(Status::default()));
        assert!(command_allowed(ui, true));
        assert!(!command_allowed(ui, false));
        let snapshot = |outcome| Status {
            phase: Phase::Listening,
            error: None,
            records: (1..=11)
                .rev()
                .map(|bytes| Record {
                    time: format!("2026-12-19 13:04:{bytes:02}"),
                    kind: ContentKind::Image,
                    bytes,
                    outcome: if bytes == 11 {
                        outcome
                    } else {
                        Outcome::Success
                    },
                    reason: (outcome == Outcome::Unconfirmed && bytes == 11)
                        .then(|| "未确认本次传输".into()),
                })
                .collect(),
        };
        apply_status(ui, Ok(snapshot(Outcome::Uploading)));
        assert!(!command_allowed(ui, true));
        assert!(command_allowed(ui, false));
        ui.set_confirm_kind(3);
        assert!(!command_allowed(ui, false));
        ui.set_confirm_kind(0);

        apply_status(ui, Ok(snapshot(Outcome::Unconfirmed)));
        let rows = ui.get_red_clipboard_records();
        assert_eq!(rows.row_count(), 10);
        let Some(first) = rows.row_data(0) else {
            panic!("应显示最新一条上传记录");
        };
        assert_eq!(first.time.as_str(), "2026-12-19 13:04:11");
        assert_eq!(first.kind.as_str(), "图片");
        assert_eq!(first.size.as_str(), "11 B");
        assert_eq!(first.outcome.as_str(), "结果未确认");
        assert_eq!(first.reason.as_str(), "未确认本次传输");
        apply_status(ui, Err("后台未响应".into()));
        assert_eq!(
            ui.get_red_clipboard_view().status.as_str(),
            "无法确认后台状态"
        );
        assert!(!command_allowed(ui, true));
        assert!(!command_allowed(ui, false));
        assert_eq!(ui.get_red_clipboard_records().row_count(), 10);
        apply_status(ui, Ok(Status::default()));
        assert_eq!(ui.get_red_clipboard_records().row_count(), 0);
    })
    .unwrap_or_else(|error| panic!("{error}"));
}
