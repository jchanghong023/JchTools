//! CodeAgent Token 后台维护的界面装配：请求通道与状态回包应用（自 gui.rs 拆分）。
use super::{mpsc, wake_event_loop, AppWindow, ComponentHandle, Duration, Rc, RefCell, State};
use jchtools_codeagent::codeagent::{self, CheckResult, Status};
use jchtools_ui::CodeAgentSharing;

pub(super) enum CodeAgentCommand {
    Ensure,
    Observe(bool),
    Save(String),
    SetAutoSync(bool),
    SyncNow,
}

#[derive(Clone, Copy)]
pub(super) enum CodeAgentAction {
    SaveInterval,
    SetAutoSync,
    SyncNow,
}

pub(super) struct CodeAgentMessage {
    pub(super) completed: Option<(CodeAgentAction, Result<(), String>)>,
    pub(super) status: Result<(Status, u64, bool), String>,
}

pub(super) struct CodeAgentObserver {
    pub(super) commands: mpsc::Sender<CodeAgentCommand>,
    pub(super) messages: mpsc::Receiver<CodeAgentMessage>,
}

type Poll = Result<(Status, u64, bool), String>;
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
    save_interval: fn(&str) -> Result<(), String>,
    save_auto_sync: fn(bool) -> Result<(), String>,
    sync: fn() -> Result<(), String>,
    poll: fn() -> Poll,
}

fn observe(
    mut receive: impl FnMut(bool) -> Result<Option<CodeAgentCommand>, ()>,
    send: impl Fn(CodeAgentMessage) -> bool,
    wake: impl Fn(),
    service: Maintenance,
) {
    let mut observing = false;
    while let Ok(command) = receive(observing) {
        let mut completed = None;
        let ensure = match command {
            Some(CodeAgentCommand::Ensure) => (service.ensure)(),
            Some(CodeAgentCommand::Observe(active)) => {
                observing = active;
                continue;
            }
            Some(CodeAgentCommand::Save(value)) => {
                completed = Some((
                    CodeAgentAction::SaveInterval,
                    (service.save_interval)(&value),
                ));
                Ok(())
            }
            Some(CodeAgentCommand::SetAutoSync(enabled)) => {
                completed = Some((
                    CodeAgentAction::SetAutoSync,
                    (service.save_auto_sync)(enabled),
                ));
                Ok(())
            }
            Some(CodeAgentCommand::SyncNow) => {
                completed = Some((CodeAgentAction::SyncNow, (service.sync)()));
                Ok(())
            }
            None => Ok(()),
        };
        let status = ensure.and_then(|()| (service.poll)());
        if !send(CodeAgentMessage { completed, status }) {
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

fn set_auto_sync(enabled: bool) -> Result<(), String> {
    // 停止周期检查只需保存用户选择；没有后台时也不为暂停而启动。
    codeagent::save_auto_sync(enabled)?;
    if enabled {
        ensure_maintenance().map_err(|error| format!("已保存自动同步开关，但无法确认后台运行：{error}"))?;
    }
    Ok(())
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
                    save_interval: codeagent::save_interval,
                    save_auto_sync: set_auto_sync,
                    sync: || codeagent::sync_local_now(start_resident_host),
                    poll: codeagent::status_with_settings,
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

fn service_status(status: &Status) -> String {
    if status.running {
        format!(
            "独立后台运行中 · PID {}",
            status
                .pid
                .map_or_else(|| "正在启动".into(), |pid| pid.to_string())
        )
    } else {
        "凭据维护后台未运行；仍可修改自动同步设置或立即同步".into()
    }
}

fn registry_status(result: CheckResult) -> &'static str {
    match result {
        CheckResult::Waiting => "尚未更新",
        CheckResult::Updated => "已更新",
        CheckResult::Unchanged => "无需更新",
        _ => "保留原值",
    }
}

struct ScheduleWindow<'a> {
    window: &'a AppWindow,
    sharing: CodeAgentSharing<'a>,
}

impl<'a> ScheduleWindow<'a> {
    fn new(window: &'a AppWindow) -> Self {
        Self {
            window,
            sharing: window.global(),
        }
    }
}

fn apply_codeagent_status(
    ui: &ScheduleWindow<'_>,
    status: &Status,
    display_time: &impl Fn(Option<&str>) -> String,
) {
    let window = ui.window;
    window.set_codeagent_running(status.running);
    window.set_codeagent_status(service_status(status).into());
    window.set_codeagent_last_check(status.last_check.as_deref().unwrap_or("尚未检查").into());
    window.set_codeagent_last_check_display(display_time(status.last_check.as_deref()).into());
    window.set_codeagent_result(status.result.text().into());
    window.set_codeagent_check_failed(status.result.failed());
    ui.sharing.set_credential_checked(matches!(
        status.result,
        CheckResult::Updated | CheckResult::Unchanged
    ));
    ui.sharing
        .set_registry_status(registry_status(status.result).into());
    window.set_codeagent_effective_interval(
        format!("后台当前检查间隔：{} 秒", status.interval_seconds).into(),
    );
}

struct Completion {
    reset_draft: bool,
    toast: Option<&'static str>,
    error: Option<String>,
}

fn complete(
    action: CodeAgentAction,
    result: Result<(), String>,
    status: &Poll,
    tab: i32,
) -> Completion {
    let reset_draft = result.is_ok() && matches!(action, CodeAgentAction::SaveInterval);
    let toast = match (&result, action, status, tab) {
        (Ok(()), CodeAgentAction::SyncNow, _, 4) => Some("凭证同步完成"),
        (Ok(()), CodeAgentAction::SaveInterval, Ok(_), 4) => Some("检查间隔已保存"),
        (Ok(()), CodeAgentAction::SetAutoSync, Ok((_, _, true)), 4) => Some("已启用自动同步凭证"),
        (Ok(()), CodeAgentAction::SetAutoSync, Ok((_, _, false)), 4) => Some("自动同步凭证已暂停"),
        _ => None,
    };
    Completion {
        reset_draft,
        toast,
        error: result.err(),
    }
}

enum PollUpdate {
    Ready {
        status: Status,
        interval: Option<u64>,
        auto_sync: bool,
    },
    Unavailable(String),
}

fn schedule_update(
    message: CodeAgentMessage,
    tab: i32,
    draft_edited: bool,
) -> (Option<Completion>, PollUpdate) {
    let completion = message
        .completed
        .map(|(action, result)| complete(action, result, &message.status, tab));
    let update = match message.status {
        Ok((status, interval, auto_sync)) => {
            let keep_draft = draft_edited && !completion.as_ref().is_some_and(|c| c.reset_draft);
            PollUpdate::Ready {
                status,
                interval: (!keep_draft).then_some(interval),
                auto_sync,
            }
        }
        Err(error) => PollUpdate::Unavailable(error),
    };
    (completion, update)
}

pub(super) fn apply_codeagent_messages(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    drain_observer(&ScheduleWindow::new(ui), state, format_last_check);
}

fn drain_observer(
    ui: &ScheduleWindow<'_>,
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
    ui: &ScheduleWindow<'_>,
    mut receive: impl FnMut() -> Option<CodeAgentMessage>,
    display_time: impl Fn(Option<&str>) -> String,
) {
    let window = ui.window;
    let sharing = &ui.sharing;
    while let Some(message) = receive() {
        let (completion, update) = schedule_update(
            message,
            sharing.get_tab(),
            window.get_codeagent_draft_edited(),
        );
        let action_error = completion.and_then(|completion| {
            window.set_codeagent_pending(false);
            if completion.reset_draft {
                window.set_codeagent_draft_edited(false);
            }
            if let Some(toast) = completion.toast {
                sharing.set_toast(toast.into());
            }
            completion.error
        });
        sharing.set_schedule_ready(matches!(update, PollUpdate::Ready { .. }));
        match update {
            PollUpdate::Ready {
                status,
                interval,
                auto_sync,
            } => {
                sharing.set_poll_error("".into());
                sharing.set_auto_sync(auto_sync);
                apply_codeagent_status(ui, &status, &display_time);
                if let Some(interval) = interval {
                    window.set_codeagent_interval(interval.to_string().into());
                }
            }
            PollUpdate::Unavailable(error) => {
                window.set_codeagent_status("后台状态未知".into());
                sharing.set_poll_error(error.into());
            }
        }
        if let Some(error) = action_error {
            window.set_codeagent_error(error.into());
        }
    }
}

fn submit(
    ui: &ScheduleWindow<'_>,
    action: CodeAgentAction,
    request: impl FnOnce(CodeAgentCommand) -> bool,
) {
    let window = ui.window;
    if window.get_codeagent_pending()
        || (!matches!(action, CodeAgentAction::SyncNow) && !ui.sharing.get_schedule_ready())
    {
        return;
    }
    window.set_codeagent_pending(true);
    window.set_codeagent_error("".into());
    ui.sharing.set_toast("".into());
    let command = match action {
        CodeAgentAction::SaveInterval => {
            CodeAgentCommand::Save(window.get_codeagent_interval().to_string())
        }
        CodeAgentAction::SetAutoSync => CodeAgentCommand::SetAutoSync(!ui.sharing.get_auto_sync()),
        CodeAgentAction::SyncNow => CodeAgentCommand::SyncNow,
    };
    if !request(command) {
        window.set_codeagent_pending(false);
        window.set_codeagent_error("CodeAgent 操作线程不可用".into());
    }
}

fn action_callback(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    action: CodeAgentAction,
) -> impl Fn() + 'static {
    let weak = ui.as_weak();
    let state = Rc::clone(state);
    move || {
        if let Some(ui) = weak.upgrade() {
            submit(&ScheduleWindow::new(&ui), action, |cmd| {
                request_codeagent(&state, cmd)
            });
        }
    }
}

pub(super) fn wire_codeagent(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    super::codeagent_sharing::wire_sharing(ui, state);
    ui.on_codeagent_save_interval(action_callback(ui, state, CodeAgentAction::SaveInterval));
    let sharing = ui.global::<CodeAgentSharing<'_>>();
    sharing.on_toggle_sync(action_callback(ui, state, CodeAgentAction::SetAutoSync));
    sharing.on_sync_now(action_callback(ui, state, CodeAgentAction::SyncNow));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::{model_fixture::model, run::initial_state};
    use std::cell::Cell;

    fn drain(ui: &ScheduleWindow<'_>, messages: impl IntoIterator<Item = CodeAgentMessage>) {
        let mut messages = messages.into_iter();
        apply_messages(
            ui,
            || messages.next(),
            |raw| format_check_in(raw, &chrono::Utc),
        );
    }

    fn ready(result: CheckResult, interval: u64, auto_sync: bool) -> Poll {
        Ok((
            Status {
                running: true,
                pid: Some(42),
                interval_seconds: 15,
                last_check: Some("2026-01-01T00:35:40+02:00".into()),
                result,
            },
            interval,
            auto_sync,
        ))
    }

    #[test]
    fn periodic_status_displays_last_success_but_does_not_finish_pending_edit() {
        let window = model();
        let ui = ScheduleWindow::new(&window);
        let view = &ui.sharing;
        view.set_tab(4);
        window.set_codeagent_pending(true);
        window.set_codeagent_draft_edited(true);
        window.set_codeagent_interval("91".into());
        drain(
            &ui,
            [CodeAgentMessage {
                completed: None,
                status: ready(CheckResult::Updated, 30, true),
            }],
        );
        assert!(window.get_codeagent_pending());
        assert_eq!(window.get_codeagent_interval().as_str(), "91");
        assert!(view.get_schedule_ready());
        assert!(view.get_auto_sync());
        assert!(window.get_codeagent_running());
        assert!(view.get_credential_checked());
        assert_eq!(
            window.get_codeagent_status().as_str(),
            "独立后台运行中 · PID 42"
        );
        assert_eq!(view.get_registry_status().as_str(), "已更新");
        assert_eq!(
            window.get_codeagent_last_check().as_str(),
            "2026-01-01T00:35:40+02:00"
        );
        assert_eq!(
            window.get_codeagent_last_check_display().as_str(),
            "2025-12-31 22:35:40"
        );
        assert_eq!(
            window.get_codeagent_effective_interval().as_str(),
            "后台当前检查间隔：15 秒"
        );

        drain(
            &ui,
            [CodeAgentMessage {
                completed: Some((CodeAgentAction::SaveInterval, Err("保存失败".into()))),
                status: Err("后台离线".into()),
            }],
        );
        assert!(!window.get_codeagent_pending());
        assert!(!view.get_schedule_ready());
        assert!(window.get_codeagent_running(), "a failed poll does not establish that the backend stopped");
        assert_eq!(window.get_codeagent_status().as_str(), "后台状态未知");
        assert_eq!(view.get_poll_error().as_str(), "后台离线");
        assert_eq!(window.get_codeagent_error().as_str(), "保存失败");
        assert!(window.get_codeagent_draft_edited());
        assert_eq!(window.get_codeagent_interval().as_str(), "91");
        assert!(view.get_toast().is_empty());

        drain(
            &ui,
            [CodeAgentMessage {
                completed: Some((CodeAgentAction::SaveInterval, Ok(()))),
                status: ready(CheckResult::ReadFailed, 91, false),
            }],
        );
        assert!(view.get_schedule_ready());
        assert!(!window.get_codeagent_draft_edited());
        assert!(view.get_poll_error().is_empty());
        assert!(!view.get_credential_checked());
        assert!(window.get_codeagent_check_failed());
        assert_eq!(view.get_registry_status().as_str(), "保留原值");
        assert_eq!(view.get_toast().as_str(), "检查间隔已保存");
    }

    #[test]
    fn pending_action_blocks_duplicate_requests_and_a_dead_worker_does_not_lock_the_ui() {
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
        // 注册不启动服务；已有观察者将请求留在本地内存通道。
        wire_codeagent(&window, &state);
        view.set_tab(4);
        window.set_codeagent_interval("75".into());
        window.invoke_codeagent_save_interval();
        assert!(!window.get_codeagent_pending());

        view.set_schedule_ready(true);
        window.invoke_codeagent_save_interval();
        assert!(window.get_codeagent_pending());
        view.invoke_sync_now();
        let service = || Maintenance {
            save_interval: |value| {
                if value == "75" {
                    Ok(())
                } else {
                    Err("间隔错误".into())
                }
            },
            save_auto_sync: |enabled| {
                if enabled {
                    Err("应停用自动同步".into())
                } else {
                    Ok(())
                }
            },
            sync: || panic!("保存期间不能同步"),
            poll: || {
                Ok((
                    Status {
                        result: CheckResult::Unchanged,
                        ..Status::default()
                    },
                    75,
                    false,
                ))
            },
            ..maintenance()
        };
        let run = || {
            worker.run_with(
                service(),
                || apply_codeagent_messages(&window, &state),
                |commands, _| commands.try_recv().map(Some).map_err(|_| ()),
            );
        };
        run();
        assert!(!window.get_codeagent_pending());
        assert_eq!(window.get_codeagent_interval().as_str(), "75");
        assert_eq!(view.get_toast().as_str(), "检查间隔已保存");

        view.set_auto_sync(true);
        view.invoke_toggle_sync();
        run();
        assert!(!view.get_auto_sync());
        assert_eq!(view.get_toast().as_str(), "自动同步凭证已暂停");
        drop(worker);
        view.invoke_sync_now();
        assert!(!window.get_codeagent_pending());
        assert_eq!(
            window.get_codeagent_error().as_str(),
            "CodeAgent 操作线程不可用"
        );
    }

    fn maintenance() -> Maintenance {
        Maintenance {
            ensure: || Err("无法启动后台".into()),
            save_interval: |value| {
                if value == "0" {
                    Err("间隔必须大于零".into())
                } else {
                    Ok(())
                }
            },
            save_auto_sync: |_| Ok(()),
            sync: || Ok(()),
            poll: || {
                Ok((
                    Status {
                        running: true,
                        ..Status::default()
                    },
                    60,
                    false,
                ))
            },
        }
    }

    #[test]
    fn entering_schedule_recovers_from_failed_startup_via_periodic_background_status() {
        let state = Rc::new(RefCell::new(initial_state()));
        let window = model();
        let ui = ScheduleWindow::new(&window);
        let view = &ui.sharing;
        fn render(raw: Option<&str>) -> String {
            format_check_in(raw, &chrono::Utc)
        }
        set_codeagent_observing(&state, true);
        drain_observer(&ui, &state, render);
        assert!(!view.get_schedule_ready());

        let mut launched = None;
        assert!(request_with(&state, CodeAgentCommand::Ensure, |worker| {
            launched = Some(worker)
        }));
        set_codeagent_observing(&state, true);
        let Some(worker) = launched else {
            panic!("应安排维护工作");
        };
        let errors = RefCell::new(Vec::new());
        let elapsed = Cell::new(false);
        worker.run_with(
            Maintenance {
                ensure: || Err("服务启动被拒绝".into()),
                poll: || ready(CheckResult::Updated, 75, true),
                ..maintenance()
            },
            || {
                drain_observer(&ui, &state, render);
                errors.borrow_mut().push(view.get_poll_error().to_string());
                if view.get_schedule_ready() {
                    set_codeagent_observing(&state, false);
                }
            },
            |commands, observing| {
                if observing {
                    match receive(commands, true, Duration::ZERO) {
                        Ok(None) if elapsed.replace(true) => Err(()),
                        next => next,
                    }
                } else {
                    commands.try_recv().map(Some).map_err(|_| ())
                }
            },
        );
        assert_eq!(errors.into_inner(), ["服务启动被拒绝", ""]);
        assert!(view.get_schedule_ready());
        assert!(window.get_codeagent_running());
        assert!(view.get_auto_sync());
        assert_eq!(window.get_codeagent_interval().as_str(), "75");
        assert_eq!(view.get_registry_status().as_str(), "已更新");
    }

    #[test]
    fn observer_switches_periodic_polling_and_reports_operation_failure_separately() {
        let pending = [
            (false, Some(CodeAgentCommand::Ensure)),
            (false, Some(CodeAgentCommand::Observe(true))),
            (true, None),
            (true, Some(CodeAgentCommand::Save("0".into()))),
            (true, Some(CodeAgentCommand::Observe(false))),
            (false, Some(CodeAgentCommand::SetAutoSync(false))),
            (false, Some(CodeAgentCommand::SyncNow)),
        ];
        let mut commands = pending.into_iter();
        let messages = RefCell::new(Vec::new());
        observe(
            |observing| {
                commands.next().map_or(Err(()), |(expected, command)| {
                    assert_eq!(observing, expected);
                    Ok(command)
                })
            },
            |message| {
                messages.borrow_mut().push(message);
                true
            },
            || {},
            maintenance(),
        );
        let messages = messages.into_inner();
        assert_eq!(messages.len(), 5);
        assert!(matches!(&messages[0].status, Err(err) if err == "无法启动后台"));
        assert!(matches!(
            &messages[1].status,
            Ok((Status { running: true, .. }, 60, false))
        ));
        assert!(messages[1].completed.is_none());
        assert!(
            matches!(&messages[2].completed, Some((CodeAgentAction::SaveInterval, Err(e))) if e == "间隔必须大于零")
        );
        assert!(messages[2].status.is_ok(), "保存失败仍需更新后台状态");
        assert!(matches!(
            &messages[3].completed,
            Some((CodeAgentAction::SetAutoSync, Ok(())))
        ));
        assert!(matches!(
            &messages[4].completed,
            Some((CodeAgentAction::SyncNow, Ok(())))
        ));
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
            maintenance(),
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
    fn can_pause_a_saved_schedule_without_a_running_background_but_not_guess_the_setting() {
        let window = model();
        let ui = ScheduleWindow::new(&window);
        ui.sharing.set_tab(4);
        submit(&ui, CodeAgentAction::SetAutoSync, |_| {
            panic!("unknown setting must not be inverted")
        });

        drain(&ui, [CodeAgentMessage {
            completed: None,
            status: Ok((Status::default(), 60, true)),
        }]);
        assert!(!window.get_codeagent_running());
        submit(&ui, CodeAgentAction::SetAutoSync, |command| {
            matches!(command, CodeAgentCommand::SetAutoSync(false))
        });
        assert!(window.get_codeagent_pending());
        drain(&ui, [CodeAgentMessage {
            completed: Some((CodeAgentAction::SetAutoSync, Ok(()))),
            status: Ok((Status::default(), 60, false)),
        }]);
        assert!(!ui.sharing.get_auto_sync());
        assert_eq!(ui.sharing.get_toast().as_str(), "自动同步凭证已暂停");
    }

    #[test]
    fn confirmed_manual_completion_does_not_use_the_next_background_snapshot_as_its_receipt() {
        let window = model();
        let ui = ScheduleWindow::new(&window);
        ui.sharing.set_tab(4);

        submit(&ui, CodeAgentAction::SyncNow, |command| {
            matches!(command, CodeAgentCommand::SyncNow)
        });
        assert!(window.get_codeagent_pending());
        drain(&ui, [CodeAgentMessage {
            completed: Some((CodeAgentAction::SyncNow, Ok(()))),
            status: ready(CheckResult::ReadFailed, 60, false),
        }]);
        assert!(!window.get_codeagent_pending());
        assert_eq!(ui.sharing.get_toast().as_str(), "凭证同步完成");
        assert!(window.get_codeagent_check_failed(), "最近状态仍独立显示");
    }

    #[test]
    fn lost_manual_receipt_is_not_replaced_by_an_old_success_or_retried() {
        let window = model();
        let ui = ScheduleWindow::new(&window);
        ui.sharing.set_tab(4);
        let requests = Cell::new(0);
        ui.sharing.set_toast("凭证同步完成".into());
        submit(&ui, CodeAgentAction::SyncNow, |command| {
            requests.set(requests.get() + 1);
            matches!(command, CodeAgentCommand::SyncNow)
        });
        drain(&ui, [
            CodeAgentMessage {
                completed: Some((CodeAgentAction::SyncNow, Err("未确认凭据同步结果".into()))),
                status: Err("后台离线".into()),
            },
            CodeAgentMessage {
                completed: None,
                status: ready(CheckResult::Updated, 60, false),
            },
        ]);
        assert_eq!(requests.get(), 1);
        assert!(!window.get_codeagent_pending());
        assert!(ui.sharing.get_toast().is_empty());
        assert_eq!(window.get_codeagent_error().as_str(), "未确认凭据同步结果");
    }

    #[test]
    fn completed_actions_keep_failed_interval_drafts_and_only_toast_in_schedule_tab() {
        let mut status = Ok((Status::default(), 35, true));
        let result = complete(CodeAgentAction::SaveInterval, Ok(()), &status, 4);
        assert!(result.reset_draft);
        assert_eq!(result.toast, Some("检查间隔已保存"));
        let result = complete(
            CodeAgentAction::SaveInterval,
            Err("无法保存".into()),
            &status,
            4,
        );
        assert!(!result.reset_draft);
        assert_eq!(result.toast, None);
        assert_eq!(result.error.as_deref(), Some("无法保存"));
        let result = complete(CodeAgentAction::SaveInterval, Ok(()), &status, 0);
        assert!(result.reset_draft);
        assert_eq!(result.toast, None);
        assert_eq!(
            complete(CodeAgentAction::SetAutoSync, Ok(()), &status, 4).toast,
            Some("已启用自动同步凭证")
        );
        if let Ok((_, _, auto)) = &mut status {
            *auto = false;
        }
        assert_eq!(
            complete(CodeAgentAction::SetAutoSync, Ok(()), &status, 4).toast,
            Some("自动同步凭证已暂停")
        );
        assert_eq!(
            complete(CodeAgentAction::SyncNow, Ok(()), &Err("状态未知".into()), 4).toast,
            Some("凭证同步完成")
        );
    }

    #[test]
    fn poll_updates_preserve_edits_until_interval_save_succeeds() {
        let status = || {
            Ok((
                Status {
                    running: true,
                    ..Status::default()
                },
                30,
                true,
            ))
        };
        let (_, update) = schedule_update(
            CodeAgentMessage {
                completed: None,
                status: status(),
            },
            4,
            true,
        );
        assert!(matches!(
            update,
            PollUpdate::Ready {
                interval: None,
                auto_sync: true,
                ..
            }
        ));
        let failed = CodeAgentMessage {
            completed: Some((CodeAgentAction::SaveInterval, Err("写入失败".into()))),
            status: status(),
        };
        let (completion, update) = schedule_update(failed, 4, true);
        assert!(
            matches!(completion, Some(Completion { reset_draft: false, error: Some(err), .. }) if err == "写入失败")
        );
        assert!(matches!(update, PollUpdate::Ready { interval: None, .. }));

        let saved = CodeAgentMessage {
            completed: Some((CodeAgentAction::SaveInterval, Ok(()))),
            status: status(),
        };
        let (_, update) = schedule_update(saved, 4, true);
        assert!(matches!(
            update,
            PollUpdate::Ready {
                interval: Some(30),
                ..
            }
        ));

        let failed_poll = CodeAgentMessage {
            completed: None,
            status: Err("后台不可用".into()),
        };
        let (_, update) = schedule_update(failed_poll, 4, false);
        assert!(matches!(update, PollUpdate::Unavailable(err) if err == "后台不可用"));
    }

    #[test]
    fn schedule_status_distinguishes_startup_from_unavailable_and_preserves_unknown_timestamp() {
        let stopped = Status::default();
        assert_eq!(
            service_status(&stopped),
            "凭据维护后台未运行；仍可修改自动同步设置或立即同步"
        );
        let starting = Status {
            running: true,
            ..stopped
        };
        assert_eq!(service_status(&starting), "独立后台运行中 · PID 正在启动");
        let running = Status {
            pid: Some(42),
            ..starting
        };
        assert_eq!(service_status(&running), "独立后台运行中 · PID 42");
        assert_eq!(registry_status(CheckResult::Waiting), "尚未更新");
        assert_eq!(registry_status(CheckResult::Updated), "已更新");
        assert_eq!(registry_status(CheckResult::Unchanged), "无需更新");
        assert_eq!(registry_status(CheckResult::RegistryFailed), "保留原值");
        assert_eq!(format_last_check(None), "尚未检查");
        assert_eq!(format_last_check(Some("")), "");
        assert_eq!(format_last_check(Some("未知值")), "未知值");
        assert_eq!(
            format_check_in(Some("2026-01-01T00:35:40+02:00"), &chrono::Utc),
            "2025-12-31 22:35:40",
        );
    }
}
