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

pub(super) fn request_codeagent(state: &Rc<RefCell<State>>, command: CodeAgentCommand) -> bool {
    let mut state = state.borrow_mut();
    let observer = state.codeagent_observer.get_or_insert_with(|| {
        let (commands, receiver) = mpsc::channel();
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut observing = false;
            loop {
                let command = if observing {
                    match receiver.recv_timeout(Duration::from_millis(500)) {
                        Ok(command) => Some(command),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    match receiver.recv() {
                        Ok(command) => Some(command),
                        Err(_) => return,
                    }
                };
                let mut completed = None;
                let ensure = match command {
                    Some(CodeAgentCommand::Ensure) => codeagent::ensure_started().map(|_| ()),
                    Some(CodeAgentCommand::Observe(active)) => {
                        observing = active;
                        continue;
                    }
                    Some(CodeAgentCommand::Save(value)) => {
                        completed = Some((
                            CodeAgentAction::SaveInterval,
                            codeagent::save_interval(&value),
                        ));
                        Ok(())
                    }
                    Some(CodeAgentCommand::SetAutoSync(enabled)) => {
                        completed = Some((
                            CodeAgentAction::SetAutoSync,
                            codeagent::save_auto_sync(enabled),
                        ));
                        Ok(())
                    }
                    Some(CodeAgentCommand::SyncNow) => {
                        completed = Some((CodeAgentAction::SyncNow, codeagent::sync_local_now()));
                        Ok(())
                    }
                    None => Ok(()),
                };
                let status = ensure.and_then(|()| codeagent::status_with_settings());
                if sender.send(CodeAgentMessage { completed, status }).is_err() {
                    return;
                }
                wake_event_loop();
            }
        });
        CodeAgentObserver { commands, messages }
    });
    observer.commands.send(command).is_ok()
}

pub(super) fn set_codeagent_observing(state: &Rc<RefCell<State>>, active: bool) {
    if let Some(observer) = &state.borrow().codeagent_observer {
        let _ = observer.commands.send(CodeAgentCommand::Observe(active));
    }
}

/// 展示层把 RFC 3339 时间戳转成本地易读格式；空值、尚未检查或无法解析时保留原行为/原文，
/// 不改变后台服务与持久化使用的生产者格式。
fn format_last_check(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "尚未检查".into();
    };
    chrono::DateTime::parse_from_rfc3339(raw).map_or_else(
        |_| raw.to_string(),
        |time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        },
    )
}

fn apply_codeagent_status(ui: &AppWindow, status: &Status) {
    ui.set_codeagent_running(status.running);
    ui.set_codeagent_status(
        if status.running {
            format!(
                "独立后台运行中 · PID {}",
                status
                    .pid
                    .map_or_else(|| "正在启动".into(), |pid| pid.to_string())
            )
        } else {
            "独立后台未运行；重新打开页面可启动".into()
        }
        .into(),
    );
    ui.set_codeagent_last_check(status.last_check.as_deref().unwrap_or("尚未检查").into());
    ui.set_codeagent_last_check_display(format_last_check(status.last_check.as_deref()).into());
    ui.set_codeagent_result(status.result.text().into());
    ui.set_codeagent_check_failed(status.result.failed());
    let view = ui.global::<CodeAgentSharing<'_>>();
    view.set_credential_checked(matches!(
        status.result,
        CheckResult::Updated | CheckResult::Unchanged
    ));
    view.set_registry_status(
        match status.result {
            CheckResult::Waiting => "尚未更新",
            CheckResult::Updated => "已更新",
            CheckResult::Unchanged => "无需更新",
            _ => "保留原值",
        }
        .into(),
    );
    ui.set_codeagent_effective_interval(
        format!("后台当前检查间隔：{} 秒", status.interval_seconds).into(),
    );
}

pub(super) fn apply_codeagent_messages(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    loop {
        let message = state
            .borrow()
            .codeagent_observer
            .as_ref()
            .and_then(|observer| observer.messages.try_recv().ok());
        let Some(message) = message else { return };
        let view = ui.global::<CodeAgentSharing<'_>>();
        let action_error = message.completed.and_then(|(action, result)| {
            ui.set_codeagent_pending(false);
            if result.is_ok() && matches!(action, CodeAgentAction::SaveInterval) {
                ui.set_codeagent_draft_edited(false);
            }
            if let (Ok(()), Ok((status, _, auto))) = (&result, &message.status) {
                if view.get_tab() == 4 {
                    let feedback = match action {
                        CodeAgentAction::SaveInterval => "检查间隔已保存",
                        CodeAgentAction::SetAutoSync if *auto => "已启用自动同步凭证",
                        CodeAgentAction::SetAutoSync => "自动同步凭证已暂停",
                        CodeAgentAction::SyncNow if status.result.failed() => "凭证同步失败",
                        CodeAgentAction::SyncNow => "凭证同步完成",
                    };
                    view.set_toast(feedback.into());
                }
            }
            result.err()
        });
        view.set_schedule_ready(message.status.is_ok());
        match message.status {
            Ok((status, interval, auto_sync)) => {
                view.set_poll_error("".into());
                view.set_auto_sync(auto_sync);
                apply_codeagent_status(ui, &status);
                if !ui.get_codeagent_draft_edited() {
                    ui.set_codeagent_interval(interval.to_string().into());
                }
            }
            Err(error) => {
                ui.set_codeagent_running(false);
                ui.set_codeagent_status("后台状态未知".into());
                view.set_poll_error(error.into());
            }
        }
        if let Some(error) = action_error {
            ui.set_codeagent_error(error.into());
        }
    }
}

fn submit(ui: &AppWindow, state: &Rc<RefCell<State>>, command: impl FnOnce() -> CodeAgentCommand) {
    if ui.get_codeagent_pending() {
        return;
    }
    ui.set_codeagent_pending(true);
    ui.set_codeagent_error("".into());
    if !request_codeagent(state, command()) {
        ui.set_codeagent_pending(false);
        ui.set_codeagent_error("CodeAgent 操作线程不可用".into());
    }
}

pub(super) fn wire_codeagent(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    super::codeagent_sharing::wire_sharing(ui, state);
    let weak = ui.as_weak();
    let observer = state.clone();
    ui.on_codeagent_save_interval(move || {
        if let Some(ui) = weak.upgrade() {
            if !ui.global::<CodeAgentSharing<'_>>().get_schedule_ready() {
                return;
            }
            submit(&ui, &observer, || {
                CodeAgentCommand::Save(ui.get_codeagent_interval().to_string())
            });
        }
    });
    let sharing = ui.global::<CodeAgentSharing<'_>>();
    let weak = ui.as_weak();
    let observer = state.clone();
    sharing.on_toggle_sync(move || {
        if let Some(ui) = weak.upgrade() {
            submit(&ui, &observer, || {
                CodeAgentCommand::SetAutoSync(!ui.global::<CodeAgentSharing<'_>>().get_auto_sync())
            });
        }
    });
    let weak = ui.as_weak();
    let observer = state.clone();
    sharing.on_sync_now(move || {
        if let Some(ui) = weak.upgrade() {
            submit(&ui, &observer, || CodeAgentCommand::SyncNow);
        }
    });
}
