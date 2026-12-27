//! CodeAgent Token 后台维护的界面装配：请求通道与状态回包应用（自 gui.rs 拆分）。
use super::{mpsc, wake_event_loop, AppWindow, ComponentHandle, Duration, Rc, RefCell, State};
use jchtools_codeagent::codeagent::{self, CheckResult, Status};
use jchtools_ui::CodeAgentSharing;

pub(super) enum CodeAgentCommand {
    Ensure,
    Observe(bool),
    SyncNow,
}

struct CodeAgentMessage {
    startup_error: Option<String>,
    completed: Option<Result<(), String>>,
    status: Result<Status, String>,
}

pub(super) struct CodeAgentObserver {
    commands: mpsc::Sender<CodeAgentCommand>,
    messages: mpsc::Receiver<CodeAgentMessage>,
}

const OBSERVER_POLL: Duration = Duration::from_millis(500);

struct Worker {
    commands: mpsc::Receiver<CodeAgentCommand>,
    replies: mpsc::Sender<CodeAgentMessage>,
}

impl Worker {
    fn run(self, service: Maintenance, wake: impl Fn()) {
        self.run_with(service, wake, |commands, observing| {
            receive(commands, observing, OBSERVER_POLL)
        });
    }

    fn run_with(
        &self,
        service: Maintenance,
        wake: impl Fn(),
        mut next: impl FnMut(
            &mpsc::Receiver<CodeAgentCommand>,
            bool,
        ) -> Result<Option<CodeAgentCommand>, ()>,
    ) {
        observe(
            |observing| next(&self.commands, observing),
            |message| self.replies.send(message).is_ok(),
            wake,
            service,
        );
    }
}

impl CodeAgentObserver {
    fn request(
        slot: &mut Option<Self>,
        command: CodeAgentCommand,
        launch: impl FnOnce(Worker),
    ) -> bool {
        let observer = slot.get_or_insert_with(|| {
            let (commands, work) = mpsc::channel();
            let (replies, messages) = mpsc::channel();
            launch(Worker {
                commands: work,
                replies,
            });
            Self { commands, messages }
        });
        observer.commands.send(command).is_ok()
    }

    fn set_observing(observer: Option<&Self>, active: bool) {
        if let Some(observer) = observer {
            let _ = observer.commands.send(CodeAgentCommand::Observe(active));
        }
    }
}

struct Maintenance {
    ensure: fn() -> Result<(), String>,
    sync: fn() -> Result<(), String>,
    poll: fn() -> Result<Status, String>,
}

fn observe(
    mut receive: impl FnMut(bool) -> Result<Option<CodeAgentCommand>, ()>,
    send: impl Fn(CodeAgentMessage) -> bool,
    wake: impl Fn(),
    service: Maintenance,
) {
    let mut observing = false;
    while let Ok(command) = receive(observing) {
        let mut startup_error = None;
        let mut completed = None;
        match command {
            Some(CodeAgentCommand::Ensure) => startup_error = (service.ensure)().err(),
            Some(CodeAgentCommand::Observe(active)) => {
                observing = active;
                continue;
            }
            Some(CodeAgentCommand::SyncNow) => completed = Some((service.sync)()),
            None => {}
        }
        if !send(CodeAgentMessage {
            startup_error,
            completed,
            status: (service.poll)(),
        }) {
            return;
        }
        wake();
    }
}

fn start_resident_host() -> Result<(), String> {
    // 只恢复宿主，不重放首次开窗后触发的定时任务或其他模块。
    super::activate_background_for(jchtools_foundation::background_runtime::RESIDENT_REQUEST)
}

fn ensure_maintenance() -> Result<(), String> {
    codeagent::ensure_started_with_host(start_resident_host).map(drop)
}

fn receive(
    receiver: &mpsc::Receiver<CodeAgentCommand>,
    observing: bool,
    interval: Duration,
) -> Result<Option<CodeAgentCommand>, ()> {
    if !observing {
        return receiver.recv().map(Some).map_err(|_| ());
    }
    match receiver.recv_timeout(interval) {
        Ok(command) => Ok(Some(command)),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(()),
    }
}

pub(super) fn request_codeagent(state: &Rc<RefCell<State>>, command: CodeAgentCommand) -> bool {
    request_with(state, command, |worker| {
        std::thread::spawn(move || {
            worker.run(
                Maintenance {
                    ensure: ensure_maintenance,
                    sync: || codeagent::sync_local_now(start_resident_host),
                    poll: codeagent::status,
                },
                wake_event_loop,
            );
        });
    })
}

fn request_with(
    state: &RefCell<State>,
    command: CodeAgentCommand,
    launch: impl FnOnce(Worker),
) -> bool {
    CodeAgentObserver::request(&mut state.borrow_mut().codeagent_observer, command, launch)
}

pub(super) fn set_codeagent_observing(state: &Rc<RefCell<State>>, active: bool) {
    CodeAgentObserver::set_observing(state.borrow().codeagent_observer.as_ref(), active);
}

/// 展示层把 RFC 3339 时间戳转成本地易读格式；空值、尚未检查或无法解析时保留原行为/原文，
/// 不改变后台服务与持久化使用的生产者格式。
pub(super) fn format_last_check(raw: Option<&str>) -> String {
    format_check_in(raw, &chrono::Local)
}

fn format_check_in<T: chrono::TimeZone>(raw: Option<&str>, zone: &T) -> String
where
    T::Offset: std::fmt::Display,
{
    let Some(raw) = raw else {
        return "尚未检查".into();
    };
    chrono::DateTime::parse_from_rfc3339(raw).map_or_else(
        |_| raw.to_string(),
        |time| {
            time.with_timezone(zone)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        },
    )
}

struct MaintenanceWindow<'a> {
    window: &'a AppWindow,
    sharing: CodeAgentSharing<'a>,
}

impl<'a> MaintenanceWindow<'a> {
    fn new(window: &'a AppWindow) -> Self {
        Self {
            window,
            sharing: window.global(),
        }
    }
}

fn apply_codeagent_status(
    ui: &MaintenanceWindow<'_>,
    status: &Status,
    display_time: &impl Fn(Option<&str>) -> String,
) {
    let window = ui.window;
    window.set_codeagent_status(
        if status.running {
            ui.sharing.set_maintenance_start_error("".into());
            "运行中"
        } else {
            "未运行；可点击「立即同步凭据」重试"
        }
        .into(),
    );
    window.set_codeagent_last_check(status.last_check.as_deref().unwrap_or("尚未检查").into());
    window.set_codeagent_last_check_display(display_time(status.last_check.as_deref()).into());
    let (result, registry) = match status.result {
        CheckResult::Waiting => ("等待首次维护", "尚未更新"),
        CheckResult::Updated => ("凭据已同步", "已更新"),
        CheckResult::Unchanged => ("凭据无需更新", "无需更新"),
        CheckResult::TestFailed => ("业务测试失败，未同步", "未执行"),
        CheckResult::RegistryFailed => ("凭据同步失败", "未完成"),
        CheckResult::ReadFailed
        | CheckResult::DecodeFailed
        | CheckResult::DecryptFailed
        | CheckResult::InvalidUtf8 => ("凭据同步失败", "保留原值"),
    };
    let failed = status.result.failed();
    window.set_codeagent_result(result.into());
    window.set_codeagent_check_failed(failed);
    ui.sharing.set_credential_checked(matches!(
        status.result,
        CheckResult::Updated | CheckResult::Unchanged
    ));
    ui.sharing.set_registry_status(registry.into());
    // 后台只发布脱敏原因；升级前的失败记录可能只有结果代码。
    let detail = status
        .detail
        .as_deref()
        .unwrap_or_else(|| if failed { status.result.text() } else { "" });
    window.set_codeagent_detail(detail.into());
}

pub(super) fn apply_codeagent_messages(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    drain_observer(&MaintenanceWindow::new(ui), state, format_last_check);
}

fn drain_observer(
    ui: &MaintenanceWindow<'_>,
    state: &RefCell<State>,
    display_time: impl Fn(Option<&str>) -> String,
) {
    apply_messages(
        ui,
        || {
            state
                .borrow()
                .codeagent_observer
                .as_ref()
                .and_then(|observer| observer.messages.try_recv().ok())
        },
        display_time,
    );
}

fn apply_messages(
    ui: &MaintenanceWindow<'_>,
    mut receive: impl FnMut() -> Option<CodeAgentMessage>,
    display_time: impl Fn(Option<&str>) -> String,
) {
    let window = ui.window;
    let sharing = &ui.sharing;
    while let Some(message) = receive() {
        if let Some(error) = message.startup_error {
            sharing.set_maintenance_start_error(error.into());
        }
        match message.status {
            Ok(status) => {
                sharing.set_poll_error("".into());
                apply_codeagent_status(ui, &status, &display_time);
            }
            Err(error) => {
                window.set_codeagent_status("未知".into());
                sharing.set_poll_error(error.into());
            }
        }
        if let Some(completed) = message.completed {
            window.set_codeagent_pending(false);
            match completed {
                Ok(()) if sharing.get_tab() == 4 => {
                    sharing.set_toast("测试通过，凭据同步完成".into());
                }
                Ok(()) => {}
                Err(error) => window.set_codeagent_error(error.into()),
            }
        }
    }
}

fn submit(ui: &MaintenanceWindow<'_>, request: impl FnOnce(CodeAgentCommand) -> bool) {
    let window = ui.window;
    if window.get_codeagent_pending() {
        return;
    }
    window.set_codeagent_pending(true);
    window.set_codeagent_error("".into());
    ui.sharing.set_toast("".into());
    if !request(CodeAgentCommand::SyncNow) {
        window.set_codeagent_pending(false);
        window.set_codeagent_error("无法发送同步请求：CodeAgent 界面工作线程不可用".into());
    }
}

pub(super) fn wire_codeagent(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    super::codeagent_sharing::wire_sharing(ui, state);
    let tabs = Rc::clone(state);
    let weak_tab = ui.as_weak();
    ui.global::<CodeAgentSharing<'_>>().on_tab_selected(move |tab| {
        let Some(ui) = weak_tab.upgrade() else {
            return;
        };
        tabs.borrow_mut().codeagent_sharing.tab_selected(&ui);
        if tab == 4 && ui.get_confirm_kind() == 0
            && !tabs.borrow().close_after && !super::app_exit::foreground_stopping()
        {
            let _ = request_codeagent(&tabs, CodeAgentCommand::Ensure);
        }
        wake_event_loop();
    });
    let weak = ui.as_weak();
    let state = Rc::clone(state);
    ui.global::<CodeAgentSharing<'_>>().on_sync_now(move || {
        if let Some(ui) = weak.upgrade() {
            submit(&MaintenanceWindow::new(&ui), |command| {
                request_codeagent(&state, command)
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::{model_fixture::model, run::initial_state};
    use std::cell::Cell;

    fn drain(ui: &MaintenanceWindow<'_>, messages: impl IntoIterator<Item = CodeAgentMessage>) {
        let mut messages = messages.into_iter();
        apply_messages(
            ui,
            || messages.next(),
            |raw| format_check_in(raw, &chrono::Utc),
        );
    }

    fn snapshot(result: CheckResult, detail: Option<String>) -> CodeAgentMessage {
        CodeAgentMessage {
            startup_error: None,
            completed: None,
            status: Ok(Status {
                running: true,
                last_check: Some("2026-01-01T00:35:40+02:00".into()),
                result,
                detail,
                ..Status::default()
            }),
        }
    }

    #[test]
    fn automatic_test_failure_is_not_reported_as_registry_failure_and_keeps_full_detail() {
        let window = model();
        let ui = MaintenanceWindow::new(&window);
        let detail = format!("本机模型测试：\n{}", "测试服务暂不可用。".repeat(150));
        window.set_codeagent_pending(true);
        drain(
            &ui,
            [snapshot(CheckResult::TestFailed, Some(detail.clone()))],
        );
        assert!(window.get_codeagent_pending(), "周期状态不是手动回执");
        assert_eq!(window.get_codeagent_result().as_str(), "业务测试失败，未同步");
        assert_eq!(ui.sharing.get_registry_status().as_str(), "未执行");
        assert_eq!(window.get_codeagent_detail().as_str(), detail.as_str());
        assert_eq!(
            window.get_codeagent_last_check_display().as_str(),
            "2025-12-31 22:35:40"
        );

        let detail = "写入注册表：没有写入权限";
        drain(
            &ui,
            [snapshot(CheckResult::RegistryFailed, Some(detail.into()))],
        );
        assert_eq!(window.get_codeagent_result().as_str(), "凭据同步失败");
        assert_eq!(ui.sharing.get_registry_status().as_str(), "未完成");
        assert_eq!(window.get_codeagent_detail().as_str(), detail);

        drain(&ui, [snapshot(CheckResult::Unchanged, None)]);
        assert!(ui.sharing.get_credential_checked());
        assert_eq!(ui.sharing.get_registry_status().as_str(), "无需更新");
        assert!(window.get_codeagent_detail().is_empty());
    }

    #[test]
    fn duplicate_clicks_do_not_repeat_sync_and_a_disconnected_worker_does_not_lock_the_ui() {
        let window = model();
        let view = window.global::<CodeAgentSharing<'_>>();
        let state = Rc::new(RefCell::new(initial_state()));
        let (commands, work) = mpsc::channel();
        let (replies, messages) = mpsc::channel();
        state.borrow_mut().codeagent_observer = Some(CodeAgentObserver { commands, messages });
        let worker = Worker {
            commands: work,
            replies,
        };
        wire_codeagent(&window, &state);
        view.set_tab(4);
        view.invoke_sync_now();
        assert!(window.get_codeagent_pending());
        view.invoke_sync_now();
        let replied = Cell::new(false);
        worker.run_with(
            Maintenance {
                ensure: || panic!("手动同步不应另发启动请求"),
                sync: || Ok(()),
                poll: || {
                    Ok(Status {
                        result: CheckResult::ReadFailed,
                        ..Status::default()
                    })
                },
            },
            || {
                assert!(!replied.replace(true), "重复点击不得重复同步");
                apply_codeagent_messages(&window, &state);
            },
            |commands, _| commands.try_recv().map(Some).map_err(|_| ()),
        );
        assert!(!window.get_codeagent_pending());
        assert_eq!(view.get_toast().as_str(), "测试通过，凭据同步完成");
        assert_eq!(
            window.get_codeagent_result().as_str(),
            "凭据同步失败",
            "最近状态独立于本次回执"
        );

        drop(worker);
        view.invoke_sync_now();
        assert!(!window.get_codeagent_pending());
        assert!(view.get_toast().is_empty());
        assert!(window
            .get_codeagent_error()
            .as_str()
            .contains("无法发送同步请求"));
    }

    #[test]
    fn start_failure_survives_a_stopped_snapshot_and_clears_when_maintenance_recovers() {
        let window = model();
        let ui = MaintenanceWindow::new(&window);
        let mut inputs = [
            Some(CodeAgentCommand::Ensure),
            Some(CodeAgentCommand::Observe(true)),
            None,
        ]
        .into_iter();
        observe(
            |observing| {
                let command = inputs.next().ok_or(())?;
                if command.is_none() {
                    assert!(observing);
                }
                Ok(command)
            },
            |message| {
                drain(&ui, [message]);
                true
            },
            || {},
            Maintenance {
                ensure: || Err("服务启动被拒绝".into()),
                sync: || panic!("观察状态不应发起同步"),
                poll: || Ok(Status::default()),
            },
        );
        assert_eq!(
            ui.sharing.get_maintenance_start_error().as_str(),
            "服务启动被拒绝"
        );
        drain(&ui, [snapshot(CheckResult::Updated, None)]);
        assert_eq!(window.get_codeagent_status().as_str(), "运行中");
        assert!(ui.sharing.get_maintenance_start_error().is_empty());
        assert_eq!(ui.sharing.get_registry_status().as_str(), "已更新");
    }

    #[test]
    fn observer_exits_before_notifying_when_consumer_disappears() {
        let received = Cell::new(false);
        observe(
            |_| {
                assert!(!received.replace(true), "接收端消失后不能继续排队");
                Ok(Some(CodeAgentCommand::SyncNow))
            },
            |_| false,
            || panic!("没有结果接收者时不能唤醒界面"),
            Maintenance {
                ensure: || Ok(()),
                sync: || Ok(()),
                poll: || Ok(Status::default()),
            },
        );
        let (commands, queue) = mpsc::channel();
        assert!(commands.send(CodeAgentCommand::Observe(true)).is_ok());
        assert!(matches!(
            receive(&queue, false, Duration::ZERO),
            Ok(Some(CodeAgentCommand::Observe(true)))
        ));
        assert!(commands.send(CodeAgentCommand::Observe(false)).is_ok());
        assert!(matches!(
            receive(&queue, true, Duration::ZERO),
            Ok(Some(CodeAgentCommand::Observe(false)))
        ));
        drop(commands);
        assert!(receive(&queue, true, Duration::ZERO).is_err());
        assert!(receive(&queue, false, Duration::ZERO).is_err());
    }

    #[test]
    fn lost_manual_receipt_is_not_replaced_by_an_old_success_or_retried() {
        let window = model();
        let ui = MaintenanceWindow::new(&window);
        ui.sharing.set_tab(4);
        let requests = Cell::new(0);
        submit(&ui, |command| {
            requests.set(requests.get() + 1);
            matches!(command, CodeAgentCommand::SyncNow)
        });
        drain(
            &ui,
            [CodeAgentMessage {
                startup_error: None,
                completed: Some(Err("等待回执：未确认凭据同步结果".into())),
                status: Err("无法打开状态数据库".into()),
            }],
        );
        assert!(!window.get_codeagent_pending());
        assert!(ui.sharing.get_toast().is_empty());
        assert_eq!(ui.sharing.get_poll_error().as_str(), "无法打开状态数据库");
        assert_eq!(
            window.get_codeagent_error().as_str(),
            "等待回执：未确认凭据同步结果"
        );

        drain(&ui, [snapshot(CheckResult::Updated, None)]);
        assert_eq!(requests.get(), 1);
        assert!(ui.sharing.get_poll_error().is_empty());
        assert!(ui.sharing.get_toast().is_empty());
        assert_eq!(
            window.get_codeagent_error().as_str(),
            "等待回执：未确认凭据同步结果"
        );
    }
}
