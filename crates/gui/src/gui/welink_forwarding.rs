//! WeLink 页与设置页共享只读状态查询，启停和密钥写入只来自显式操作。
use super::{AppWindow, Cell, ComponentHandle, Duration, Rc};
use jchtools_ui::{WeLinkForwardingView, WeLinkKeyView};
use jchtools_welink_forwarding::{self as forwarding, Action, Phase, Status};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

const SETTINGS: i32 = 7;
pub(super) const SCREEN: i32 = 13;

#[derive(Default)]
struct Refresh {
    // 页面切换和显式操作会废弃已发出但尚未返回的读请求。
    revision: AtomicU64,
    in_flight: AtomicBool,
}

impl Refresh {
    fn invalidate(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
}

fn is_observed_screen(screen: i32) -> bool {
    matches!(screen, SCREEN | SETTINGS)
}

fn visible_screen(ui: &AppWindow) -> Option<i32> {
    let screen = ui.get_screen();
    (is_observed_screen(screen) && ui.window().is_visible() && !ui.window().is_minimized())
        .then_some(screen)
}

fn apply_status(ui: &AppWindow, status: Result<Status, String>) {
    let view = match status {
        Ok(status) => {
            let phase = status.phase;
            let running = matches!(
                phase,
                Phase::Running | Phase::Batching | Phase::Uploading | Phase::Retrying
            );
            WeLinkForwardingView {
                status: phase.label().into(),
                error: status.error.unwrap_or_default().into(),
                running,
                startable: matches!(phase, Phase::Stopped | Phase::Busy),
                stoppable: running || matches!(phase, Phase::Starting),
                key_locked: !matches!(phase, Phase::Stopped),
                pending_count: if matches!(phase, Phase::Busy) {
                    "".into()
                } else {
                    status.pending.to_string().into()
                },
                group_name: status.group_name.unwrap_or_default().into(),
                pid: status
                    .pid
                    .map_or_else(String::new, |pid| pid.to_string())
                    .into(),
                last_message: status.last_message.unwrap_or_default().into(),
                last_upload: status.last_upload.unwrap_or_default().into(),
            }
        }
        Err(error) => WeLinkForwardingView {
            status: "无法确认实际运行状态".into(),
            error: error.into(),
            key_locked: ui.get_welink_view().key_locked,
            ..WeLinkForwardingView::default()
        },
    };
    ui.set_welink_view(view);
}

fn apply_key_status(ui: &AppWindow, configured: Result<bool, String>) {
    let view = match configured {
        Ok(configured) => WeLinkKeyView {
            known: true,
            configured,
            ..WeLinkKeyView::default()
        },
        Err(error) => WeLinkKeyView {
            error: error.into(),
            ..WeLinkKeyView::default()
        },
    };
    ui.set_welink_key(view);
}

fn refresh(ui: &AppWindow, state: &Arc<Refresh>) {
    let Some(screen) = visible_screen(ui) else {
        return;
    };
    if !ui.get_welink_operation().is_empty() || state.in_flight.swap(true, Ordering::Relaxed) {
        return;
    }
    let key_view = ui.get_welink_key();
    let query_key = !key_view.known && key_view.error.is_empty();
    let weak = ui.as_weak();
    let state = Arc::clone(state);
    let revision = state.revision.load(Ordering::Relaxed);
    std::thread::spawn(move || {
        if query_key && state.revision.load(Ordering::Relaxed) == revision {
            let key = forwarding::key_configured();
            let state = Arc::clone(&state);
            // 设置页的密钥状态不等待后台 IPC。
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if accepts_refresh(&ui, &state, screen, revision) {
                    apply_key_status(&ui, key);
                }
            });
        }
        let result = (state.revision.load(Ordering::Relaxed) == revision)
            .then(|| forwarding::request(Action::Status));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            state.in_flight.store(false, Ordering::Relaxed);
            if let Some(result) = result.filter(|_| accepts_refresh(&ui, &state, screen, revision))
            {
                apply_status(&ui, result);
            }
        });
    });
}

fn accepts_refresh(ui: &AppWindow, state: &Refresh, screen: i32, revision: u64) -> bool {
    state.revision.load(Ordering::Relaxed) == revision && visible_screen(ui) == Some(screen)
}

enum Command {
    Start,
    Stop,
    Save(String),
    Clear,
}

enum CommandOutput {
    Service(Status),
    Key(bool),
}

impl Command {
    fn allowed(&self, ui: &AppWindow, screen: i32) -> bool {
        if ui.get_confirm_kind() != 0
            || ui.get_update_handoff()
            || !ui.get_welink_operation().is_empty()
            || super::exit_paused()
            || super::exit_stopping()
        {
            return false;
        }
        let service = ui.get_welink_view();
        let key = ui.get_welink_key();
        match self {
            Self::Start => screen == SCREEN && service.startable && key.configured,
            Self::Stop => screen == SCREEN && service.stoppable,
            Self::Save(value) => {
                screen == SETTINGS && key.known && !service.key_locked && !value.is_empty()
            }
            Self::Clear => screen == SETTINGS && key.configured && !service.key_locked,
        }
    }

    fn pending_text(&self) -> &'static str {
        match self {
            Self::Start => "正在请求启动转发…",
            Self::Stop => "正在请求停止转发…",
            Self::Save(_) => "正在保存 DB Key…",
            Self::Clear => "正在清除 DB Key…",
        }
    }

    fn perform(self) -> Result<CommandOutput, String> {
        match self {
            Self::Start => forwarding::request(Action::Start).map(CommandOutput::Service),
            Self::Stop => forwarding::request(Action::Stop).map(CommandOutput::Service),
            Self::Save(value) => forwarding::save_key(&value).map(|()| CommandOutput::Key(true)),
            Self::Clear => forwarding::clear_key().map(|()| CommandOutput::Key(false)),
        }
    }
}

fn send_command(ui: &AppWindow, state: &Arc<Refresh>, command: Command) {
    let Some(screen) = visible_screen(ui) else {
        return;
    };
    if !command.allowed(ui, screen) {
        return;
    }
    state.invalidate();
    ui.set_welink_operation(command.pending_text().into());
    ui.set_welink_operation_error("".into());
    ui.set_welink_key_notice("".into());
    let weak = ui.as_weak();
    let state = Arc::clone(state);
    std::thread::spawn(move || {
        let result = command.perform();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_welink_operation("".into());
            if ui.get_screen() == screen {
                match result {
                    Ok(CommandOutput::Service(status)) => apply_status(&ui, Ok(status)),
                    Ok(CommandOutput::Key(configured)) => {
                        apply_key_status(&ui, Ok(configured));
                        let notice = if configured {
                            "DB Key 已保存。"
                        } else {
                            "DB Key 已清除。"
                        };
                        ui.set_welink_key_notice(notice.into());
                    }
                    Err(error) => {
                        if screen == SCREEN {
                            // 请求失败不代表后台一定停止；等待下一次真实状态查询。
                            apply_status(&ui, Err(error.clone()));
                            ui.set_welink_key(WeLinkKeyView::default());
                        }
                        ui.set_welink_operation_error(error.into());
                    }
                }
            }
            refresh(&ui, &state);
        });
    });
}

pub(super) fn wire(ui: &AppWindow) -> Rc<slint::Timer> {
    let state = Arc::new(Refresh::default());
    let dispatch = {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        move |command| {
            if let Some(ui) = weak.upgrade() {
                send_command(&ui, &state, command);
            }
        }
    };
    let start = dispatch.clone();
    ui.on_welink_start(move || start(Command::Start));
    let stop = dispatch.clone();
    ui.on_welink_stop(move || stop(Command::Stop));
    let save = dispatch.clone();
    ui.on_welink_key_save(move |value| save(Command::Save(value.to_string())));
    ui.on_welink_key_clear(move || dispatch(Command::Clear));

    let timer = Rc::new(slint::Timer::default());
    let page_changed = {
        let current = Cell::new(None);
        let weak = ui.as_weak();
        let timer = Rc::downgrade(&timer);
        move || {
            let (Some(ui), Some(timer)) = (weak.upgrade(), timer.upgrade()) else {
                return;
            };
            let screen = ui.get_screen();
            let page = is_observed_screen(screen).then_some(screen);
            if current.replace(page) == page {
                return;
            }
            state.invalidate();
            timer.stop();
            if page.is_some() {
                ui.set_welink_view(WeLinkForwardingView::default());
                ui.set_welink_key(WeLinkKeyView::default());
                ui.set_welink_operation_error("".into());
                ui.set_welink_key_notice("".into());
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
    // 首帧观察器之后接线；普通启动既不查配置，也不启动刷新定时器。
    page_changed();
    ui.on_welink_visibility_changed(page_changed);
    timer
}

#[cfg(test)]
#[test]
fn welink_controls_follow_metadata_and_confirmed_service_state() {
    super::gui_tests::with_gui(|app| {
        let ui = &app.ui;
        ui.invoke_select_tool("welink-forwarding".into());
        assert_eq!(ui.get_screen(), SCREEN);
        let status = |phase| Status {
            phase,
            pid: Some(42),
            group_name: Some("redomp".into()),
            pending: 3,
            last_message: None,
            last_upload: None,
            error: None,
        };
        apply_status(ui, Ok(status(Phase::Stopped)));
        apply_key_status(ui, Ok(false));
        assert!(!Command::Start.allowed(ui, SCREEN));
        apply_key_status(ui, Err("无法读取配置".into()));
        assert!(!ui.get_welink_key().known);
        assert!(!Command::Start.allowed(ui, SCREEN));
        apply_key_status(ui, Ok(true));
        assert!(Command::Start.allowed(ui, SCREEN));

        apply_status(ui, Ok(status(Phase::Starting)));
        assert!(!Command::Start.allowed(ui, SCREEN));
        assert!(Command::Stop.allowed(ui, SCREEN));
        assert!(!ui.get_welink_view().running);
        apply_status(ui, Ok(status(Phase::Retrying)));
        assert_eq!(ui.get_welink_view().pending_count.as_str(), "3");
        assert!(Command::Stop.allowed(ui, SCREEN));
        assert!(!Command::Clear.allowed(ui, SETTINGS));
        assert!(!Command::Save("replacement".into()).allowed(ui, SETTINGS));
        ui.set_welink_operation("正在请求停止转发…".into());
        assert!(!Command::Stop.allowed(ui, SCREEN));
        ui.set_welink_operation("".into());
        apply_status(ui, Ok(status(Phase::Stopping)));
        assert!(!Command::Start.allowed(ui, SCREEN));
        assert!(!Command::Stop.allowed(ui, SCREEN));
        apply_status(ui, Err("后台未响应".into()));
        assert_eq!(ui.get_welink_view().status.as_str(), "无法确认实际运行状态");
        assert!(!Command::Start.allowed(ui, SCREEN));
        assert!(!Command::Stop.allowed(ui, SCREEN));
        apply_status(
            ui,
            Ok(Status {
                pid: None,
                group_name: None,
                pending: 0,
                ..status(Phase::Busy)
            }),
        );
        assert!(ui.get_welink_view().pending_count.is_empty());
        assert!(Command::Start.allowed(ui, SCREEN));
        assert!(!Command::Stop.allowed(ui, SCREEN));
        apply_status(ui, Ok(status(Phase::Stopped)));
        assert!(Command::Clear.allowed(ui, SETTINGS));
        apply_key_status(ui, Ok(false));
        assert!(!Command::Clear.allowed(ui, SETTINGS));
        assert!(!Command::Start.allowed(ui, SCREEN));
    })
    .unwrap_or_else(|error| panic!("{error}"));
}
