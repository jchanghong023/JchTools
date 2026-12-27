//! CS-20：复用 GUI 的消息泵。只在当前页批量展示结果，离开时后台仍独立运行。
use super::{
    guarded, model_of, number, AppWindow, CodeAgentSharing, ComponentHandle, Duration, Instant, Rc,
    RefCell, SharingUi, SharingView,
};
use jchtools_codeagent::sharing::model_test::{Run, Snapshot};

const TAB: i32 = 6;
pub(super) struct Active {
    run: TrialRun,
    painted: Option<Instant>,
    displayed: Option<u64>,
}

impl Active {
    pub(super) fn next_refresh(&self, tab: i32, now: Instant) -> Instant {
        if tab == TAB {
            self.painted.map_or(now, |t| t + Duration::from_millis(250))
        } else if self.run.finished() {
            now
        } else if self.run.stopping() {
            now + Duration::from_millis(250)
        } else {
            // 隐藏时只检查终态，不绘制预览。
            now + Duration::from_secs(1)
        }
    }
}

fn present(view: &impl SharingView, stats: &Snapshot, displayed: &mut Option<u64>) {
    let secs = stats.elapsed.as_secs();
    let elapsed = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    view.set_trial_total(number(stats.total).into());
    view.set_trial_ok(number(stats.success).into());
    view.set_trial_failed(number(stats.failed).into());
    view.set_trial_rate(stats.rate().into());
    view.set_trial_detail(
        format!(
            "运行时间  {elapsed}     当前并发  {}/{}     平均耗时  {}     取消  {}",
            stats.in_flight(),
            stats.target,
            stats.average(),
            stats.cancelled
        )
        .into(),
    );
    view.set_trial_error(stats.error.into());
    let preview = &stats.preview;
    let progress = if preview.id == 0 {
        format!("等待模型输出 · 已用 {elapsed}")
    } else {
        let phase = if preview.ended {
            "已结束"
        } else if preview.answer.trim().is_empty() {
            "正在思考"
        } else {
            "正在接收正文"
        };
        format!("#{:04}  {phase}", preview.id)
    };
    view.set_trial_progress(progress.into());
    view.set_trial_thinking(preview.thinking.as_str().into());
    view.set_trial_answer(preview.answer.as_str().into());
    let completed = stats.total - stats.in_flight();
    if *displayed != Some(completed) {
        view.set_trial_lines(model_of(
            stats.lines.iter().map(|s| s.as_str().into()).collect(),
        ));
        *displayed = Some(completed);
    }
}

enum TrialRun {
    Service(Run),
    #[cfg(test)]
    InMemory(tests::RunState),
}

impl TrialRun {
    fn stop(&self) {
        match self {
            Self::Service(run) => run.stop(),
            #[cfg(test)]
            Self::InMemory(run) => run.stopping.set(true),
        }
    }
    fn stopping(&self) -> bool {
        match self {
            Self::Service(run) => run.stopping(),
            #[cfg(test)]
            Self::InMemory(run) => run.stopping.get(),
        }
    }
    fn finished(&self) -> bool {
        match self {
            Self::Service(run) => run.finished(),
            #[cfg(test)]
            Self::InMemory(run) => run.finished.get(),
        }
    }
    fn snapshot(&self) -> Snapshot {
        match self {
            Self::Service(run) => run.snapshot(),
            #[cfg(test)]
            Self::InMemory(run) => run.snapshot.borrow().clone(),
        }
    }
}

fn stop(trial: Option<&Active>) -> bool {
    if let Some(active) = trial {
        active.run.stop();
        true
    } else {
        false
    }
}

fn refresh(view: &impl SharingView, trial: &mut Option<Active>, clock: impl FnOnce() -> Instant) {
    let Some(active) = trial else {
        return;
    };
    let done = active.run.finished();
    let now = clock();
    if !done && (view.get_tab() != TAB || active.next_refresh(view.get_tab(), now) > now) {
        return;
    }
    active.painted = Some(now);
    present(view, &active.run.snapshot(), &mut active.displayed);
    view.set_trial_stopping(!done && active.run.stopping());
    if done {
        *trial = None;
        view.set_trial_active(false);
    }
}

impl SharingUi {
    pub(in crate::gui) fn stop_trial(&self) -> bool {
        stop(self.trial.as_ref())
    }

    pub(in crate::gui) fn shutdown_trial(&mut self) {
        self.trial = None;
    }

    pub(super) fn refresh_trial(&mut self, view: &impl SharingView) {
        refresh(view, &mut self.trial, Instant::now);
    }

    #[cfg(test)]
    pub(in crate::gui) fn install_test_trial(&mut self) {
        self.trial = Some(Active {
            run: TrialRun::InMemory(tests::RunState::default()),
            painted: None,
            displayed: None,
        });
    }
}

fn start(
    view: &impl SharingView,
    trial: &mut Option<Active>,
    launch: impl FnOnce(&str, &str, &str) -> Result<TrialRun, String>,
    clock: impl FnOnce() -> Instant,
) -> bool {
    if view.get_tab() != TAB || !view.get_ready() || view.get_busy() || trial.is_some() {
        return false;
    }
    match launch(
        &view.get_trial_parallel(),
        &view.get_trial_account(),
        &view.get_model(),
    ) {
        Ok(run) => {
            *trial = Some(Active {
                run,
                painted: None,
                displayed: None,
            });
            view.set_trial_error("".into());
            view.set_trial_active(true);
            refresh(view, trial, clock);
            true
        }
        Err(message) => {
            view.set_trial_error(message.into());
            false
        }
    }
}

fn request_stop(view: &impl SharingView, trial: Option<&Active>) {
    if stop(trial) {
        view.set_trial_stopping(true);
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<crate::gui::State>>) {
    wire_with(
        ui,
        state,
        |parallel, account, model| Run::start(parallel, account, model).map(TrialRun::Service),
        Instant::now,
        super::wake_event_loop,
    );
}

fn wire_with(
    ui: &AppWindow,
    state: &Rc<RefCell<crate::gui::State>>,
    launch: impl Fn(&str, &str, &str) -> Result<TrialRun, String> + 'static,
    clock: impl Fn() -> Instant + 'static,
    wake: impl Fn() + 'static,
) {
    bind!(ui, state, on_start_trial, |view, sharing| {
        if start(&view, &mut sharing.trial, &launch, &clock) {
            wake();
        }
    });
    bind!(ui, state, on_stop_trial, |view, sharing| {
        request_stop(&view, sharing.trial.as_ref());
    });
}

#[cfg(test)]
mod tests {
    use super::super::{tests::controller_model, Model};
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Default)]
    pub(super) struct RunState {
        pub(super) finished: Rc<Cell<bool>>,
        pub(super) stopping: Rc<Cell<bool>>,
        pub(super) snapshot: Rc<RefCell<Snapshot>>,
    }

    #[test]
    fn trial_throttles_intermediate_output_but_displays_completion_after_leaving() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        let now = Instant::now();
        view.set_tab(TAB);
        view.set_ready(true);
        view.set_trial_parallel("2".into());
        view.set_trial_account("alice".into());
        view.set_model("model".into());
        let backend = RunState::default();
        let backend_for_launch = backend.clone();
        let launched = Cell::new(false);
        wire_with(
            &model,
            &state,
            move |parallel, account, model| {
                assert!(!launched.replace(true), "不能开始第二轮");
                if (parallel, account, model) != ("2", "alice", "model") {
                    return Err("测试草稿错误".into());
                }
                Ok(TrialRun::InMemory(backend_for_launch.clone()))
            },
            move || now,
            || {},
        );
        view.invoke_start_trial();
        assert!(view.get_trial_active());
        assert_eq!(
            view.get_trial_progress().as_str(),
            "等待模型输出 · 已用 00:00:00"
        );
        view.invoke_start_trial();

        let elapsed = Duration::from_millis(250);
        {
            let mut stats = backend.snapshot.borrow_mut();
            stats.total = 2;
            stats.target = 2;
            stats.elapsed = Duration::from_secs(3_661);
            stats.preview.id = 1;
            stats.preview.thinking = "思考片段".into();
        }
        let paint = |time| {
            refresh(
                &view,
                &mut state.borrow_mut().codeagent_sharing.trial,
                || time,
            )
        };
        paint(now + Duration::from_millis(249));
        assert_eq!(view.get_trial_total().as_str(), "0");
        paint(now + elapsed);
        assert_eq!(view.get_trial_total().as_str(), "2");
        assert_eq!(view.get_trial_progress().as_str(), "#0001  正在思考");
        assert_eq!(view.get_trial_thinking().as_str(), "思考片段");
        assert!(view.get_trial_detail().contains("01:01:01"));

        backend.snapshot.borrow_mut().preview.answer = "正文".into();
        paint(now + elapsed * 2);
        assert_eq!(view.get_trial_progress().as_str(), "#0001  正在接收正文");
        view.invoke_stop_trial();
        assert!(view.get_trial_stopping());
        paint(now + elapsed * 3);
        assert!(view.get_trial_stopping(), "状态刷新不能撤销已送达的取消");
        view.set_tab(0);
        let mut stats = backend.snapshot.borrow_mut();
        stats.success = 1;
        stats.cancelled = 1;
        stats.preview.ended = true;
        stats.lines.push_back("第一个请求成功".into());
        drop(stats);
        paint(now + elapsed * 4);
        assert!(view.get_trial_active());
        assert_eq!(view.get_trial_lines().row_count(), 0);
        backend.finished.set(true);
        paint(now + elapsed * 4);
        assert!(!view.get_trial_active());
        assert!(!view.get_trial_stopping());
        assert_eq!(view.get_trial_progress().as_str(), "#0001  已结束");
        assert_eq!(view.get_trial_rate().as_str(), "100.00%");
        assert_eq!(
            view.get_trial_lines()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            ["第一个请求成功"]
        );
        assert_eq!(view.get_trial_answer().as_str(), "正文");
    }

    #[test]
    fn successful_trial_start_clears_previous_error() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        let reject = Cell::new(true);
        wire_with(
            &model,
            &state,
            move |_, _, _| {
                if reject.replace(false) {
                    Err("并行数无效".into())
                } else {
                    Ok(TrialRun::InMemory(RunState::default()))
                }
            },
            Instant::now,
            || {},
        );
        view.set_tab(TAB);
        view.set_ready(true);
        view.invoke_start_trial();
        assert_eq!(view.get_trial_error().as_str(), "并行数无效");
        assert!(!view.get_trial_active());
        view.invoke_start_trial();
        assert!(view.get_trial_error().is_empty());
        assert!(view.get_trial_active());
    }

    #[test]
    fn failed_trial_start_reports_error_without_activating_or_polling() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        wire_with(
            &model,
            &state,
            |_, _, _| Err("并行数无效".into()),
            Instant::now,
            || panic!("启动失败不能安排刷新"),
        );
        view.invoke_start_trial();
        assert!(view.get_trial_error().is_empty());
        view.set_tab(TAB);
        view.set_ready(true);
        view.set_busy(true);
        view.invoke_start_trial();
        assert!(view.get_trial_error().is_empty());
        view.set_busy(false);
        view.invoke_start_trial();
        assert_eq!(view.get_trial_error().as_str(), "并行数无效");
        view.invoke_stop_trial();
        assert!(!view.get_trial_active());
        assert!(!view.get_trial_stopping());
    }
}
