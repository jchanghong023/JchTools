//! 任务事实从拥有实际回执/取消令牌的状态读取，不从按钮是否可用推断。
use super::super::{ui_pump::PumpView, Control, RuntimeMode, State};
use jchtools_ui::SnapPreferenceSave;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum Scope {
    Window,
    Application,
    ReadOnly,
}

#[derive(Clone, Copy)]
pub(in crate::gui) enum Cancel<'a> {
    Engine(&'a Control),
    Flag(&'a AtomicBool),
    Callback(Callback),
}

#[derive(Clone, Copy)]
pub(in crate::gui) enum Callback {
    ExtractCount,
    Meeting,
    Clipboard,
    Trial,
    ProxyTest,
    VisualTransfer,
    Migration,
}

impl Cancel<'_> {
    pub(in crate::gui) fn signal(self) -> bool {
        match self {
            Self::Engine(control) => control.request_cancel(),
            Self::Flag(flag) => !flag.swap(true, Ordering::AcqRel),
            _ => unreachable!("界面任务须由所属控制器取消"),
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::gui) enum Phase<'a> {
    Cancelable(Cancel<'a>),
    Saving,
    Publishing,
    Draining,
}

#[derive(Clone, Copy, Default)]
pub(in crate::gui) struct Observers {
    pub meeting: bool,
    pub clipboard: bool,
    pub migration: bool,
}

#[derive(Clone, Copy)]
pub(in crate::gui) struct Job<'a> {
    pub label: &'static str,
    scope: Scope,
    pub phase: Phase<'a>,
    slot: usize,
}

impl<'a> Job<'a> {
    fn window(label: &'static str, phase: Phase<'a>) -> Self {
        Self::with_scope(label, Scope::Window, phase)
    }

    fn with_scope(label: &'static str, scope: Scope, phase: Phase<'a>) -> Self {
        Self {
            label,
            scope,
            phase,
            slot: 0,
        }
    }

    pub(in crate::gui) fn affects(self, scope: Scope) -> bool {
        self.scope == Scope::Window
            || (self.scope == Scope::Application && scope == Scope::Application)
    }

    pub(in crate::gui) fn holds_window_confirmation(self) -> bool {
        matches!(self.phase, Phase::Publishing)
    }

    pub(in crate::gui) fn confirmation_key(self) -> (usize, &'static str) {
        // 任务清单的同名行可同时存在；展示名称不能代替被确认的具体工作。
        (self.slot, self.label)
    }
}

fn flag(cancel: Option<&AtomicBool>) -> Phase<'_> {
    cancel
        .filter(|cancel| !cancel.load(Ordering::Acquire))
        .map_or(Phase::Draining, |cancel| {
            Phase::Cancelable(Cancel::Flag(cancel))
        })
}

fn runtime_label(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::Organizer => "目录整理",
        RuntimeMode::Extract => "递归解压",
        RuntimeMode::Md => "MD 整理",
        RuntimeMode::Git => "Git 文件任务",
        RuntimeMode::MarkdownConverter => "文件转 Markdown",
    }
}

pub(in crate::gui) fn runtime<'a>(
    ui: Option<&impl PumpView>,
    state: Option<&'a State>,
) -> Option<Job<'a>> {
    let mode = state.map_or(RuntimeMode::Organizer, |state| state.runtime);
    let engine = state.and_then(|state| state.control.as_deref());
    let converter = state
        .filter(|state| state.runtime == RuntimeMode::MarkdownConverter)
        .and_then(|state| state.convert_cancel.as_deref());
    (ui.is_some_and(PumpView::get_busy) || engine.is_some() || converter.is_some()).then(|| {
        Job::window(
            runtime_label(mode),
            match engine {
                Some(control) if !control.is_cancelled() => {
                    Phase::Cancelable(Cancel::Engine(control))
                }
                Some(_) => Phase::Draining,
                None => flag(converter),
            },
        )
    })
}

fn primary<'a>(ui: Option<&impl PumpView>, state: Option<&'a State>) -> [Option<Job<'a>>; 7] {
    let preflight = state.is_some_and(|s| {
        s.convert_preparing
            || (s.runtime != RuntimeMode::MarkdownConverter && s.convert_cancel.is_some())
    }) || ui.is_some_and(PumpView::get_convert_preparing);
    let settings_cancel = state.and_then(|s| s.convert_init_cancel.as_deref());
    let snap_cancel = state.and_then(|s| s.snap_init_cancel.as_deref());
    let runtime_job = runtime(ui, state);
    [
        runtime_job,
        preflight.then(|| {
            Job::window(
                "文件转 Markdown 启动检查",
                flag(state.and_then(|s| s.convert_cancel.as_deref())),
            )
        }),
        (ui.is_some_and(PumpView::get_convert_initializing) || settings_cancel.is_some())
            .then(|| Job::window("可选组件或运行设置", flag(settings_cancel))),
        ui.is_some_and(PumpView::get_convert_runtime_saving)
            .then(|| Job::window("可选组件或运行设置", Phase::Saving)),
        (ui.is_some_and(PumpView::get_snap_initializing) || snap_cancel.is_some())
            .then(|| Job::window("截图组件初始化", flag(snap_cancel))),
        ui.is_some_and(PumpView::get_update_install_pending)
            .then(|| Job::window("应用更新操作", Phase::Draining)),
        ui.is_some_and(PumpView::get_visual_transfer_active)
            .then(|| {
                Job::window(
                    "视觉传输",
                    Phase::Cancelable(Cancel::Callback(Callback::VisualTransfer)),
                )
            }),
    ]
}

/// 设置保留原来的并发限制，不把所有离开窗口的等待项当作设置冲突。
pub(in crate::gui) fn settings_busy(ui: &impl PumpView) -> bool {
    primary(Some(ui), None).into_iter().any(|job| job.is_some())
}

/// 就绪补查不等截图初始化；预检已经收到自己的终态后也用此口径。
pub(in crate::gui) fn markdown_busy(
    ui: &impl PumpView,
    state: &State,
    preflight_completed: bool,
) -> bool {
    let [runtime, preflight, initializing, saving, ..] = primary(Some(ui), Some(state));
    runtime.or(initializing).or(saving).is_some() || (!preflight_completed && preflight.is_some())
}

pub(in crate::gui) fn capture<'a>(
    ui: Option<&impl PumpView>,
    state: &'a State,
    observers: Observers,
) -> impl Iterator<Item = Job<'a>> {
    let [runtime, preflight, initializing, saving, snap, install, visual] =
        primary(ui, Some(state));
    let meeting = ui.is_some_and(PumpView::meeting_pending);
    let meeting_save = ui.is_some_and(PumpView::meeting_saving);
    let sharing_save = ui.is_some_and(PumpView::accounts_saving);
    let trial = ui.and_then(PumpView::model_trial_stopping);
    [
        runtime,
        preflight,
        initializing,
        saving,
        snap,
        ui.filter(|ui| ui.get_snap_copy_saving()).map(|ui| {
            Job::window(
                "保存图片复制设置",
                if ui.get_snap_copy_confirming() {
                    Phase::Draining
                } else {
                    Phase::Saving
                },
            )
        }),
        ui.and_then(|ui| match ui.get_snap_preference_save() {
            SnapPreferenceSave::Idle => None,
            SnapPreferenceSave::Login => Some(Job::window("保存登录启动设置", Phase::Saving)),
            SnapPreferenceSave::Hotkey => Some(Job::window("保存截图识别热键", Phase::Saving)),
            SnapPreferenceSave::ConfirmingHotkey => {
                Some(Job::window("保存截图识别热键", Phase::Draining))
            }
        }),
        (state.pending_selection != 0 || state.plan_recompute_inflight != 0)
            .then(|| Job::window("保存目录整理计划", Phase::Saving)),
        meeting.then(|| Job::window("会议预约前台操作", Phase::Draining)),
        meeting_save.then(|| Job::window("会议预约前台操作", Phase::Saving)),
        observers.meeting.then(|| {
            Job::window(
                "会议预约前台操作",
                Phase::Cancelable(Cancel::Callback(Callback::Meeting)),
            )
        }),
        observers.clipboard.then(|| {
            Job::window(
                "跨机剪贴板",
                Phase::Cancelable(Cancel::Callback(Callback::Clipboard)),
            )
        }),
        trial.map(|stopping| {
            Job::window(
                "模型试用",
                if stopping {
                    Phase::Draining
                } else {
                    Phase::Cancelable(Cancel::Callback(Callback::Trial))
                },
            )
        }),
        (ui.is_some_and(PumpView::sharing_operation) || sharing_save).then(|| {
            Job::window(
                "模型共享配置或连接测试",
                if sharing_save {
                    Phase::Saving
                } else {
                    Phase::Draining
                },
            )
        }),
        ui.is_some_and(PumpView::accounts_reading).then(|| {
            Job::with_scope(
                "模型共享配置或连接测试",
                Scope::Application,
                Phase::Draining,
            )
        }),
        ui.is_some_and(PumpView::get_codeagent_pending)
            .then(|| Job::window("CodeAgent 操作", Phase::Draining)),
        ui.is_some_and(PumpView::scheduled_operation)
            .then(|| Job::window("定时任务管理", Phase::Draining)),
        ui.is_some_and(PumpView::get_system_pressure_pending)
            .then(|| Job::window("系统压力记录操作", Phase::Draining)),
        ui.is_some_and(PumpView::get_update_check_pending)
            .then(|| Job::window("应用更新操作", Phase::Draining)),
        install,
        observers.migration.then(|| {
            Job::with_scope(
                "运行目录启动迁移",
                Scope::Application,
                Phase::Cancelable(Cancel::Callback(Callback::Migration)),
            )
        }),
        ui.is_some_and(PumpView::welink_operation)
            .then(|| Job::window("WeLink 黄区转发操作", Phase::Draining)),
        ui.is_some_and(PumpView::red_clipboard_operation)
            .then(|| Job::window("红区粘贴板操作", Phase::Draining)),
        ui.is_some_and(PumpView::get_proxy_testing).then(|| {
            Job::window(
                "代理延迟测试",
                Phase::Cancelable(Cancel::Callback(Callback::ProxyTest)),
            )
        }),
        ui.is_some_and(PumpView::get_proxy_writing)
            .then(|| Job::window("保存代理设置", Phase::Saving)),
        visual,
        ui.is_some_and(PumpView::file_server_saving)
            .then(|| Job::window("保存文件服务器发布配置", Phase::Publishing)),
        state.extract_count_cancel.is_some().then(|| {
            Job::with_scope(
                "解压范围清点",
                Scope::ReadOnly,
                Phase::Cancelable(Cancel::Callback(Callback::ExtractCount)),
            )
        }),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(slot, job)| job.map(|job| Job { slot, ..job }))
}

/// 确认后先向仍属于本次决定的任务发出信号，再由拥有任务的控制器处理回调。
pub(in crate::gui) fn request_stop(
    ui: Option<&impl PumpView>,
    state: &std::cell::RefCell<State>,
    observers: Observers,
    scope: Scope,
    mut dispatch: impl FnMut(Callback),
) {
    let pending_callbacks = {
        let state = state.borrow();
        // 空闲的窗口观察器也要拆除，避免在收尾中再触发查询；不会停止后台宿主。
        let mut pending = (1 << (Callback::Meeting as u8)) | (1 << (Callback::Clipboard as u8));
        if scope == Scope::Application {
            // 即使首帧迁移尚未进入工作线程，也不允许它在整应用退出后启动。
            pending |= 1 << (Callback::Migration as u8);
        }
        for job in capture(ui, &state, observers) {
            let Phase::Cancelable(cancel) = job.phase else {
                continue;
            };
            // 窗口自己的只读工作无需确认，但也不能在关闭后继续查询。
            if job.affects(scope)
                || matches!(
                    cancel,
                    Cancel::Callback(Callback::ExtractCount | Callback::Meeting)
                )
            {
                match cancel {
                    Cancel::Callback(callback) => pending |= 1 << (callback as u8),
                    _ => {
                        cancel.signal();
                    }
                }
            }
        }
        pending
    };
    // Slint 回调可重新借用 State，必须在释放上面的借用之后执行。
    for callback in [
        Callback::ExtractCount,
        Callback::Meeting,
        Callback::Clipboard,
        Callback::Trial,
        Callback::ProxyTest,
        Callback::VisualTransfer,
        Callback::Migration,
    ] {
        if pending_callbacks & (1 << (callback as u8)) != 0 {
            dispatch(callback);
        }
    }
}

pub(in crate::gui) fn labels<'a>(
    jobs: impl Iterator<Item = Job<'a>>,
    scope: Scope,
) -> Vec<&'static str> {
    let mut labels = Vec::new();
    for job in jobs.filter(|job| job.affects(scope)) {
        push_label(&mut labels, job.label);
    }
    labels
}

pub(in crate::gui) fn push_label(labels: &mut Vec<&'static str>, label: &'static str) {
    if !labels.contains(&label) {
        labels.push(label);
    }
}
