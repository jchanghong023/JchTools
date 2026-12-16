//! CS-20：复用 GUI 的消息泵。只在当前页批量展示结果，离开时后台仍独立运行。
use super::{
    guarded, model_of, number, AppWindow, CodeAgentSharing, ComponentHandle, Duration, Instant, Rc,
    RefCell, SharingUi,
};
use jchtools_codeagent::sharing::model_test::{Run, Snapshot};

const TAB: i32 = 6;
pub(super) struct Active {
    run: Run,
    painted: Option<Instant>,
    displayed: Option<u64>,
}

impl Active {
    pub(super) fn next_refresh(
        &self,
        view: &CodeAgentSharing<'_>,
        now: Instant,
    ) -> Option<Instant> {
        (view.get_tab() == TAB)
            .then(|| self.painted.map_or(now, |t| t + Duration::from_millis(250)))
    }
}

fn present(view: &CodeAgentSharing<'_>, stats: &Snapshot, displayed: &mut Option<u64>) {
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

impl SharingUi {
    pub(in crate::gui) fn stop_trial(&self) {
        if let Some(active) = &self.trial {
            active.run.stop();
        }
    }

    pub(in crate::gui) fn shutdown_trial(&mut self) {
        self.trial = None;
    }

    pub(super) fn refresh_trial(&mut self, view: &CodeAgentSharing<'_>) {
        let Some(active) = &mut self.trial else {
            return;
        };
        let done = active.run.finished();
        let now = Instant::now();
        if !done && active.next_refresh(view, now).is_none_or(|due| due > now) {
            return;
        }
        active.painted = Some(now);
        present(view, &active.run.snapshot(), &mut active.displayed);
        view.set_trial_stopping(!done && active.run.stopping());
        if done {
            self.trial = None;
            view.set_trial_active(false);
        }
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<crate::gui::State>>) {
    bind!(ui, state, on_start_trial, |view, sharing| {
        if view.get_tab() != TAB || !view.get_ready() || view.get_busy() || sharing.trial.is_some()
        {
            return;
        }
        match Run::start(
            &view.get_trial_parallel(),
            &view.get_trial_account(),
            &view.get_model(),
        ) {
            Ok(run) => {
                sharing.trial = Some(Active {
                    run,
                    painted: None,
                    displayed: None,
                });
                view.set_trial_active(true);
                sharing.refresh_trial(&view);
                super::wake_event_loop();
            }
            Err(message) => view.set_trial_error(message.into()),
        }
    });
    bind!(ui, state, on_stop_trial, |view, sharing| {
        if sharing.trial.is_some() {
            sharing.stop_trial();
            view.set_trial_stopping(true);
        }
    });
}
